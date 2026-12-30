use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{
    CustomClientConfig, PolicyConfig, RouteFramework, RouteSourceConfig, ServiceConfig,
    WorkspaceConfig, write_config_atomically,
};
use crate::error::{LaineError, Result};
use crate::git::{GitRepo, WORKTREE_REV, is_staged_rev, is_worktree_rev, to_git_posix_path};
use crate::graph::routes_match;
use crate::laravel::extract_laravel_routes;
use crate::model::{ExtractionDiagnostic, ExtractionFailure, ExtractionStage, Severity};
use crate::openapi::{OpenApiSnapshot, canonical_route_key};
use crate::url::{matching_http_url, normalize_relative_path};

/// Registry mapping named workspaces (e.g. `commerce`, `project-b`) to their
/// `laine.toml` file paths so developers can maintain multiple isolated ecosystems
/// even when repositories live side-by-side in the same parent folder.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceRegistry {
    pub version: u32,
    #[serde(default)]
    pub workspaces: BTreeMap<String, PathBuf>,
}

/// Summary of a local Git repository discovered by `scan_directory`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredRepo {
    pub name: String,
    pub path: PathBuf,
    pub framework: Option<RouteFramework>,
    pub route_files: Vec<PathBuf>,
    pub route_prefix: Option<String>,
    pub openapi: Option<PathBuf>,
    pub detected_kind: String,
}

/// Resolved `(config_path, repo_name)` context for `laine check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedContext {
    pub config_path: PathBuf,
    pub repo_name: String,
    pub workspace_name: Option<String>,
}

/// Distinguishes single-repo and multi-repo zero-config ephemeral workspaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EphemeralWorkspaceKind {
    SingleRepo,
    MultiRepo,
}

/// Origin of a resolved workspace: either an on-disk `laine.toml` or an in-memory ephemeral scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceSource {
    File {
        config_path: PathBuf,
        workspace_name: Option<String>,
    },
    Ephemeral {
        /// Canonical root of the Git repository (`SingleRepo`) or scanned directory (`MultiRepo`).
        root: PathBuf,
        kind: EphemeralWorkspaceKind,
    },
}

impl WorkspaceSource {
    /// Returns the canonical path used to derive the workspace identity and cache filename.
    pub fn identity_path(&self) -> PathBuf {
        match self {
            Self::File { config_path, .. } => normalize_absolute_path(config_path),
            Self::Ephemeral { root, .. } => normalize_absolute_path(root),
        }
    }

    /// Returns a human-readable label for CLI/MCP reports and diagnostics.
    pub fn display_label(&self) -> String {
        match self {
            Self::File { config_path, .. } => config_path.display().to_string(),
            Self::Ephemeral {
                root,
                kind: EphemeralWorkspaceKind::SingleRepo,
            } => format!("ephemeral (single-repo): {}", root.display()),
            Self::Ephemeral {
                root,
                kind: EphemeralWorkspaceKind::MultiRepo,
            } => format!("ephemeral (multi-repo): {}", root.display()),
        }
    }

    /// Returns true if this workspace was synthesized in memory without a `laine.toml`.
    pub fn is_ephemeral(&self) -> bool {
        matches!(self, Self::Ephemeral { .. })
    }

    /// Returns the registered workspace name when resolved from `~/.laine/workspaces.toml`.
    pub fn workspace_name(&self) -> Option<&str> {
        match self {
            Self::File { workspace_name, .. } => workspace_name.as_deref(),
            Self::Ephemeral { .. } => None,
        }
    }

    /// Returns the ephemeral workspace kind when synthesized in memory.
    pub fn ephemeral_kind(&self) -> Option<EphemeralWorkspaceKind> {
        match self {
            Self::File { .. } => None,
            Self::Ephemeral { kind, .. } => Some(*kind),
        }
    }
}

/// A loaded workspace configuration together with its source and base directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkspace {
    pub source: WorkspaceSource,
    pub config: WorkspaceConfig,
    /// Base directory for resolving relative paths (`config_path.parent()` or `root`).
    pub config_dir: PathBuf,
    /// Calls that ephemeral discovery could not attribute to a single producer.
    pub client_ambiguities: Vec<ClientAmbiguity>,
    /// Attribution rules of an ephemeral multi-repo workspace, where consumers share nothing.
    pub attribution: Option<Attribution>,
    /// Producer catalogues or consumer snapshots that ephemeral discovery could not read.
    pub inference_failures: Vec<ExtractionDiagnostic>,
}

/// The snapshots zero-config inference reads, matching the ones the caller will analyze.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferenceRevisions {
    /// Producer revisions in preference order. A repository that cannot resolve any uses `HEAD`.
    pub producer: Vec<String>,
    pub consumer: String,
}

impl Default for InferenceRevisions {
    fn default() -> Self {
        Self {
            producer: vec!["HEAD".to_owned(), WORKTREE_REV.to_owned()],
            consumer: "HEAD".to_owned(),
        }
    }
}

impl InferenceRevisions {
    /// For a comparison of two producer revisions.
    pub fn diff(base: &str, head: &str, consumer: &str) -> Self {
        Self {
            producer: vec![head.to_owned(), base.to_owned()],
            consumer: consumer.to_owned(),
        }
    }

    /// For a command that reads the producer at one revision.
    pub fn snapshot(producer: &str, consumer: &str) -> Self {
        Self {
            producer: vec![producer.to_owned()],
            consumer: consumer.to_owned(),
        }
    }

    // `init` and `workspace edit` describe the checkout as it is on disk.
    fn working_tree() -> Self {
        Self {
            consumer: WORKTREE_REV.to_owned(),
            ..Self::default()
        }
    }

    // Resolve the producer revisions that exist in this repository.
    fn producer_in(&self, git: &GitRepo) -> Vec<String> {
        let mut resolved: Vec<String> = self
            .producer
            .iter()
            .filter_map(|rev| resolve_snapshot(git, rev))
            .collect();
        if resolved.is_empty() {
            resolved.extend(resolve_snapshot(git, "HEAD"));
        }
        resolved.dedup();
        resolved
    }
}

// Keep the pseudo-revisions as they are and pin everything else to a commit.
fn resolve_snapshot(git: &GitRepo, rev: &str) -> Option<String> {
    if is_worktree_rev(rev) {
        Some(WORKTREE_REV.to_owned())
    } else if is_staged_rev(rev) {
        Some(rev.to_owned())
    } else {
        git.resolve_revision(rev).ok()
    }
}

/// Framework route paths of one snapshot and the files that could not be extracted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogRoutes {
    pub paths: Vec<String>,
    pub failed_files: Vec<String>,
}

/// Resolves the calls of one consumer snapshot that need no client mapping, given the services and
/// the consumer's environment.
pub trait NativeCalls:
    Fn(
    &GitRepo,
    &ServiceConfig,
    &str,
    &[ServiceConfig],
    &BTreeMap<String, String>,
) -> Result<Vec<NativeCall>>
{
}

impl<F> NativeCalls for F where
    F: Fn(
        &GitRepo,
        &ServiceConfig,
        &str,
        &[ServiceConfig],
        &BTreeMap<String, String>,
    ) -> Result<Vec<NativeCall>>
{
}

// For callers without language analyzers, which infer from routes alone.
fn no_native_calls(
    _: &GitRepo,
    _: &ServiceConfig,
    _: &str,
    _: &[ServiceConfig],
    _: &BTreeMap<String, String>,
) -> Result<Vec<NativeCall>> {
    Ok(Vec::new())
}

impl From<Vec<String>> for CatalogRoutes {
    fn from(paths: Vec<String>) -> Self {
        Self {
            paths,
            failed_files: Vec::new(),
        }
    }
}

impl ResolvedWorkspace {
    /// Loads a workspace configuration from an on-disk `laine.toml`.
    pub fn from_file(config_path: &Path, workspace_name: Option<String>) -> Result<Self> {
        let config = WorkspaceConfig::load_from_path(config_path)?;
        Ok(Self::from_loaded_file(config_path, workspace_name, config))
    }

    fn from_loaded_file(
        config_path: &Path,
        workspace_name: Option<String>,
        config: WorkspaceConfig,
    ) -> Self {
        // Canonicalize the parent, not the file, so a discovered, symlinked `laine.toml` keeps
        // resolving relative service paths from the directory it was found in.
        let config_dir = normalize_absolute_path(config_dir_for_path(config_path));
        Self {
            source: WorkspaceSource::File {
                config_path: normalize_absolute_path(config_path),
                workspace_name,
            },
            config,
            config_dir,
            client_ambiguities: Vec::new(),
            attribution: None,
            inference_failures: Vec::new(),
        }
    }

    /// The configuration that applies to one consumer. An explicit file is shared by all of them;
    /// an ephemeral multi-repo workspace gives each its own environment and wrappers.
    pub fn config_for(&self, consumer: &str) -> Cow<'_, WorkspaceConfig> {
        let Some(scope) = self
            .attribution
            .as_ref()
            .and_then(|attribution| attribution.consumers.get(consumer))
        else {
            return Cow::Borrowed(&self.config);
        };
        Cow::Owned(WorkspaceConfig {
            env: scope.env.clone(),
            // The producer is chosen per call, so extraction only records the wrapper's name.
            clients: scope
                .wrappers
                .keys()
                .map(|callee| CustomClientConfig {
                    consumer_service: Some(consumer.to_owned()),
                    callee: callee.clone(),
                    target_service: format!("{WRAPPER_TARGET}{callee}"),
                    path_prefix: None,
                })
                .collect(),
            ..self.config.clone()
        })
    }

    /// The notice for workspaces without configuration, where nothing proves that every consumer
    /// was seen.
    pub fn inference_notice(&self) -> Option<&'static str> {
        Some(match self.source.ephemeral_kind()? {
            EphemeralWorkspaceKind::SingleRepo => SINGLE_REPOSITORY_NOTICE,
            EphemeralWorkspaceKind::MultiRepo if self.config.services.len() > 1 => {
                INFERRED_CONSUMERS_NOTICE
            }
            EphemeralWorkspaceKind::MultiRepo => ONLY_REPOSITORY_NOTICE,
        })
    }

    /// Adds the diagnostics for consumer calls that inference may have missed for `producer`,
    /// skipping files the analysis already reports, and the notice that consumers may be missing.
    /// `extracted` holds the calls that only the extraction could see.
    pub fn add_coverage_gaps(
        &self,
        producer: &str,
        producer_revision: &str,
        extracted: &[ClientAmbiguity],
        diagnostics: &mut Vec<ExtractionDiagnostic>,
    ) {
        let ambiguous = self
            .client_ambiguities
            .iter()
            .chain(extracted)
            .filter(|ambiguity| ambiguity.candidates.iter().any(|c| c == producer))
            .map(|ambiguity| ExtractionDiagnostic {
                repo: ambiguity.consumer.clone(),
                revision: ambiguity.revision.clone(),
                file: ambiguity.file.clone(),
                stage: ExtractionStage::Consumer,
                code: ExtractionFailure::DataflowLimitReached,
                line: None,
                json_pointer: None,
                remediation: ambiguity.remediation().to_owned(),
            });
        for gap in self.inference_failures.iter().cloned().chain(ambiguous) {
            if !diagnostics
                .iter()
                .any(|known| known.repo == gap.repo && known.file == gap.file)
            {
                diagnostics.push(gap);
            }
        }
        if let Some(notice) = self.inference_notice() {
            diagnostics.push(ExtractionDiagnostic {
                repo: producer.to_owned(),
                revision: producer_revision.to_owned(),
                file: "laine.toml".to_owned(),
                stage: ExtractionStage::Consumer,
                code: ExtractionFailure::DataflowLimitReached,
                line: None,
                json_pointer: None,
                remediation: notice.to_owned(),
            });
        }
    }

    /// Warnings for consumer calls left unattributed, which would otherwise be silently missing
    /// from reports. With `producer`, only the ambiguities that involve it are returned.
    pub fn client_warnings(&self, producer: Option<&str>) -> Vec<String> {
        self.client_ambiguities
            .iter()
            .filter(|ambiguity| {
                producer.is_none_or(|name| ambiguity.candidates.iter().any(|c| c == name))
            })
            .map(|ambiguity| {
                let (consumer, file) = (&ambiguity.consumer, &ambiguity.file);
                let candidates = ambiguity.candidates.join(", ");
                let problem = match &ambiguity.callee {
                    Some(callee) => format!(
                        "calls through `{callee}` in '{consumer}' may target {candidates}, \
                         but nothing confirms which"
                    ),
                    None => format!(
                        "calls in '{consumer}' ({file}) may target {candidates}, \
                         but their base URL does not name a repository"
                    ),
                };
                format!(
                    "{problem}, so consumers may be missing. {}",
                    ambiguity.remediation()
                )
            })
            .collect()
    }
}

/// A resolved workspace paired with the selected target service/repository name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub workspace: ResolvedWorkspace,
    pub repo_name: String,
}

/// Hard cardinality caps for guarded ephemeral multi-repo directory scanning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EphemeralScanLimits {
    pub max_entries: usize,
    pub max_repos: usize,
}

impl Default for EphemeralScanLimits {
    fn default() -> Self {
        Self {
            max_entries: 256,
            max_repos: 32,
        }
    }
}

impl WorkspaceRegistry {
    pub fn empty() -> Self {
        Self {
            version: 1,
            workspaces: BTreeMap::new(),
        }
    }

    /// Returns the base directory for Laine user state (`$LAINE_HOME` or `~/.laine`).
    pub fn default_home_dir() -> Result<PathBuf> {
        if let Ok(custom_home) = env::var("LAINE_HOME")
            && !custom_home.trim().is_empty()
        {
            return Ok(PathBuf::from(custom_home));
        }

        let home = env::var("USERPROFILE")
            .or_else(|_| env::var("HOME"))
            .map(PathBuf::from)
            .map_err(|_| {
                LaineError::ConfigInvalid(
                    "could not determine home directory (set LAINE_HOME, HOME, or USERPROFILE)"
                        .into(),
                )
            })?;

        Ok(home.join(".laine"))
    }

    /// Returns the default registry path (`$LAINE_HOME/workspaces.toml` or `~/.laine/workspaces.toml`).
    pub fn default_path() -> Result<PathBuf> {
        Ok(Self::default_home_dir()?.join("workspaces.toml"))
    }

    /// Construye la ruta administrada a partir de un nombre válido de workspace.
    /// (`$LAINE_HOME/configs/<name>.toml` or `~/.laine/configs/<name>.toml`).
    pub fn default_config_path(workspace_name: &str) -> Result<PathBuf> {
        validate_workspace_name(workspace_name)?;
        Ok(Self::default_home_dir()?
            .join("configs")
            .join(format!("{workspace_name}.toml")))
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::empty());
        }
        Self::read_from_path(path)
    }

    /// Read an existing registry, including its version check.
    pub(crate) fn read_from_path(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).map_err(|source| LaineError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let reg: WorkspaceRegistry = toml::from_str(&raw)?;
        if reg.version != 1 {
            return Err(LaineError::ConfigInvalid(format!(
                "unsupported workspace registry version {} (expected 1)",
                reg.version
            )));
        }
        Ok(reg)
    }

    // Guarda el registro completo mediante un reemplazo atómico.
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        let serialized = toml::to_string_pretty(self)
            .map_err(|err| LaineError::ConfigInvalid(err.to_string()))?;
        write_config_atomically(path, serialized.as_bytes())
    }

    // Registra un nombre válido y exige una solicitud explícita para sustituirlo.
    pub fn register(&mut self, name: &str, config_path: PathBuf, replace: bool) -> Result<()> {
        validate_workspace_name(name)?;
        if self.workspaces.contains_key(name) && !replace {
            return Err(LaineError::ConfigInvalid(format!(
                "workspace '{name}' already exists. Use workspace add --replace to replace it."
            )));
        }
        let normalized = normalize_absolute_path(&config_path);
        self.workspaces.insert(name.to_owned(), normalized);
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> bool {
        self.workspaces.remove(name).is_some()
    }
}

// Rechaza nombres que no serían un único componente de archivo en todas las plataformas.
pub fn validate_workspace_name(name: &str) -> Result<()> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem[3..].chars().count() == 1
        && stem[3..]
            .chars()
            .any(|digit| matches!(digit, '1'..='9' | '¹' | '²' | '³')));
    if name.trim().is_empty()
        || name.ends_with([' ', '.'])
        || reserved
        || name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
    {
        return Err(LaineError::ConfigInvalid(
            "workspace name must be a single portable filename component".into(),
        ));
    }
    Ok(())
}

/// Scans immediate subdirectories of `root` for local Git repositories and detects
/// their backend route framework, OpenAPI specs, and consumer stack without executing code.
/// Directory aliases that resolve to the same repository are offered once.
pub fn scan_directory(root: &Path) -> Result<Vec<DiscoveredRepo>> {
    if !root.exists() {
        return Err(LaineError::ConfigInvalid(format!(
            "scan directory does not exist: {}",
            root.display()
        )));
    }

    let entries = fs::read_dir(root).map_err(|source| LaineError::Io {
        path: root.to_path_buf(),
        source,
    })?;

    let mut repos = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| LaineError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name_os) = path.file_name() else {
            continue;
        };
        let name = name_os.to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if !path.join(".git").exists() {
            continue;
        }

        repos.push(inspect_git_repo(&name, &path, &mut Vec::new()));
    }

    repos.sort_by(|a, b| a.name.cmp(&b.name));
    let mut seen_paths = Vec::new();
    repos.retain(|repo| {
        if seen_paths
            .iter()
            .any(|path: &PathBuf| same_repository_path(path, &repo.path))
        {
            return false;
        }
        seen_paths.push(repo.path.clone());
        true
    });
    Ok(repos)
}

/// Returns a reason string if `dir` is an unsafe root for automatic ephemeral multi-repo scanning
/// (filesystem roots, `$HOME`/`$USERPROFILE`, `std::env::temp_dir()`, or OS system directories).
/// Subdirectories inside `$HOME` and `std::env::temp_dir()` are allowed.
pub fn is_unsafe_ephemeral_scan_root(dir: &Path) -> Option<&'static str> {
    let target = normalize_absolute_path(dir);
    if target.parent().is_none() {
        return Some("filesystem root");
    }

    for var in ["HOME", "USERPROFILE"] {
        if let Ok(raw) = env::var(var)
            && !raw.trim().is_empty()
        {
            let candidate = normalize_absolute_path(Path::new(&raw));
            if same_repository_path(&target, &candidate) {
                return Some("user home directory");
            }
        }
    }

    let temp_root = normalize_absolute_path(&env::temp_dir());
    if same_repository_path(&target, &temp_root) {
        return Some("system temporary directory");
    }

    #[cfg(windows)]
    {
        for var in [
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramData",
        ] {
            if let Ok(raw) = env::var(var)
                && !raw.trim().is_empty()
            {
                let candidate = normalize_absolute_path(Path::new(&raw));
                if same_repository_path(&target, &candidate) {
                    return Some("operating system directory");
                }
            }
        }
        if let Ok(drive) = env::var("SystemDrive")
            && !drive.trim().is_empty()
        {
            let users = normalize_absolute_path(Path::new(&format!("{drive}\\Users")));
            if same_repository_path(&target, &users) {
                return Some("operating system directory");
            }
        }
        for literal in [r"C:\Users", r"C:\Windows"] {
            let candidate = normalize_absolute_path(Path::new(literal));
            if same_repository_path(&target, &candidate) {
                return Some("operating system directory");
            }
        }
    }

    #[cfg(not(windows))]
    {
        const UNIX_OS_DIRS: &[&str] = &[
            "/etc",
            "/usr",
            "/var",
            "/opt",
            "/bin",
            "/sbin",
            "/lib",
            "/proc",
            "/sys",
            "/dev",
            "/tmp",
            "/private/tmp",
            "/Users",
            "/home",
            "/Volumes",
        ];
        for literal in UNIX_OS_DIRS {
            let raw = Path::new(literal);
            let candidate = normalize_absolute_path(raw);
            if same_repository_path(&target, raw) || same_repository_path(&target, &candidate) {
                return Some("operating system directory");
            }
        }
    }

    None
}

/// Guarded depth-1 scan of immediate subdirectories for zero-config multi-repo workspaces.
/// Refuses unsafe roots before reading, does not follow directory symlinks, skips dot-prefixed
/// and common build/dependency directories, and enforces `max_entries` and `max_repos` hard caps.
pub fn scan_directory_ephemeral(
    root: &Path,
    limits: EphemeralScanLimits,
) -> Result<Vec<DiscoveredRepo>> {
    scan_ephemeral_at(root, limits, &InferenceRevisions::default()).map(|(repos, _)| repos)
}

fn scan_ephemeral_at(
    root: &Path,
    limits: EphemeralScanLimits,
    revisions: &InferenceRevisions,
) -> Result<(Vec<DiscoveredRepo>, Vec<ExtractionDiagnostic>)> {
    if let Some(reason) = is_unsafe_ephemeral_scan_root(root) {
        return Err(LaineError::ConfigInvalid(format!(
            "refusing to scan {} ({reason}) in zero-config mode; cd into a repository or run `laine init --scan <dir> --workspace <name>`",
            root.display()
        )));
    }
    if !root.exists() {
        return Err(LaineError::ConfigInvalid(format!(
            "scan directory does not exist: {}",
            root.display()
        )));
    }

    let entries = fs::read_dir(root).map_err(|source| LaineError::Io {
        path: root.to_path_buf(),
        source,
    })?;

    let mut entries_seen = 0usize;
    let mut repos = Vec::new();
    let mut failures = Vec::new();
    for entry in entries {
        entries_seen += 1;
        if entries_seen > limits.max_entries {
            return Err(LaineError::ConfigInvalid(format!(
                "directory {} has more than {} entries; refusing ephemeral multi-repo scan. cd into a repository or run `laine init --scan {} --workspace <name>`",
                root.display(),
                limits.max_entries,
                root.display()
            )));
        }
        let entry = entry.map_err(|source| LaineError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let Some(name_os) = path.file_name() else {
            continue;
        };
        let name = name_os.to_string_lossy().into_owned();
        if name.starts_with('.')
            || matches!(
                name.as_str(),
                "node_modules" | "target" | "vendor" | "dist" | "build"
            )
        {
            continue;
        }
        let Some(git) = checkout_rooted_at(&path) else {
            continue;
        };
        if repos.len() >= limits.max_repos {
            return Err(LaineError::ConfigInvalid(format!(
                "directory {} contains more than {} Git repositories; refusing ephemeral multi-repo scan. cd into a repository or run `laine init --scan {} --workspace <name>`",
                root.display(),
                limits.max_repos,
                root.display()
            )));
        }

        repos.push(inspect_snapshot(
            &name,
            &path,
            &git,
            &revisions.producer_in(&git),
            &mut failures,
        ));
    }

    repos.sort_by(|a, b| a.name.cmp(&b.name));
    let mut seen_paths = Vec::new();
    repos.retain(|repo| {
        if seen_paths
            .iter()
            .any(|path: &PathBuf| same_repository_path(path, &repo.path))
        {
            return false;
        }
        seen_paths.push(repo.path.clone());
        true
    });
    Ok((repos, failures))
}

// A `.git` entry counts only when Git opens a checkout rooted at that folder. Linked worktrees
// and submodules keep `.git` as a file and pass.
fn checkout_rooted_at(path: &Path) -> Option<GitRepo> {
    if !path.join(".git").exists() {
        return None;
    }
    GitRepo::discover(path).ok().filter(|git| {
        same_repository_path(
            &normalize_absolute_path(git.root()),
            &normalize_absolute_path(path),
        )
    })
}

/// Builds the service and environment configuration from the selected repositories.
pub fn build_workspace_config(
    repos: &[DiscoveredRepo],
    config_dir: &Path,
    use_relative_paths: bool,
) -> WorkspaceConfig {
    let config_dir_abs = normalize_absolute_path(config_dir);

    let services: Vec<_> = repos
        .iter()
        .map(|repo| {
            let repo_abs = normalize_absolute_path(&repo.path);
            let stored_path = if use_relative_paths {
                repo_abs
                    .strip_prefix(&config_dir_abs)
                    .map(|rel| PathBuf::from(".").join(rel))
                    .unwrap_or(repo_abs)
            } else {
                repo_abs
            };

            let routes = repo.framework.map(|framework| RouteSourceConfig {
                framework,
                files: repo.route_files.clone(),
                prefix: repo.route_prefix.clone(),
            });

            let base_urls = if repo.openapi.is_some() || routes.is_some() {
                vec![format!("http://{}", repo.name)]
            } else {
                Vec::new()
            };

            ServiceConfig {
                subdir: None,
                include: Vec::new(),
                name: repo.name.clone(),
                path: stored_path,
                openapi: repo.openapi.clone(),
                routes,
                base_urls,
            }
        })
        .collect();

    WorkspaceConfig {
        version: 1,
        env: detect_shared_env_urls(&services, config_dir),
        services,
        clients: Vec::new(),
        policy: PolicyConfig {
            fail_on: Severity::High,
            ignore_endpoints: Vec::new(),
            fail_on_unresolved: false,
        },
        cache_path: None,
    }
}

/// Infers the common parent directory containing a workspace's repositories so
/// `laine workspace edit <name>` can rescan sibling repos automatically.
pub fn infer_workspace_scan_dir(config: &WorkspaceConfig, config_path: &Path) -> Option<PathBuf> {
    let config_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut parents: Vec<PathBuf> = Vec::new();
    for service in &config.services {
        let raw = if service.path.is_absolute() {
            service.path.clone()
        } else {
            config_dir.join(&service.path)
        };
        let abs = normalize_absolute_path(&raw);
        if let Some(parent) = abs.parent() {
            parents.push(parent.to_path_buf());
        }
    }

    let first = parents.first()?.clone();
    let mut common: Vec<_> = first.components().collect();
    for parent in &parents[1..] {
        let comps: Vec<_> = parent.components().collect();
        let mut shared = 0usize;
        while shared < common.len() && shared < comps.len() {
            let same = if cfg!(windows) {
                common[shared]
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&comps[shared].as_os_str().to_string_lossy())
            } else {
                common[shared] == comps[shared]
            };
            if same {
                shared += 1;
            } else {
                break;
            }
        }
        common.truncate(shared);
    }

    if common.is_empty() {
        None
    } else {
        Some(common.into_iter().collect())
    }
}

/// Inspects a single repository directory into a `DiscoveredRepo` descriptor.
pub fn inspect_repo_path(path: &Path) -> DiscoveredRepo {
    inspect_git_repo(&repo_name(path), path, &mut Vec::new())
}

/// Like `inspect_repo_path`, also returning the project files detection could not use.
pub fn inspect_repo_path_with_failures(path: &Path) -> (DiscoveredRepo, Vec<ExtractionDiagnostic>) {
    let mut failures = Vec::new();
    let repo = inspect_git_repo(&repo_name(path), path, &mut failures);
    (repo, failures)
}

fn repo_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "service".to_string())
}

/// Updates an existing `WorkspaceConfig` with a new repository selection while preserving
/// existing policy, cache path, manual env/client entries, and per-service overrides.
pub fn merge_workspace_config(
    existing: &WorkspaceConfig,
    selected: &[DiscoveredRepo],
    config_dir: &Path,
) -> WorkspaceConfig {
    let mut merged = build_workspace_config(selected, config_dir, false);
    merged.policy = existing.policy.clone();
    merged.cache_path = existing.cache_path.clone();

    // Keep names and overrides attached to the same repository across scans.
    let mut retained_names = BTreeSet::new();
    let configured_repos: Vec<_> = existing
        .services
        .iter()
        .map(|service| (workspace_service_path(config_dir, service), service))
        .collect();
    merged.services = merged
        .services
        .into_iter()
        .flat_map(|service| {
            let mut retained = Vec::new();
            for (_, old) in configured_repos
                .iter()
                .filter(|(path, _)| same_repository_path(path, &service.path))
            {
                retained_names.insert(old.name.as_str());
                if old.normalized_subdir().is_some() || !old.include.is_empty() {
                    retained.push((*old).clone());
                    continue;
                }
                let mut service = service.clone();
                service.name.clone_from(&old.name);
                service.path.clone_from(&old.path);
                service.subdir.clone_from(&old.subdir);
                service.include.clone_from(&old.include);
                if old.openapi.is_some() {
                    service.openapi.clone_from(&old.openapi);
                }
                if old.routes.is_some() {
                    service.routes.clone_from(&old.routes);
                }
                if old.openapi.is_some() || old.routes.is_some() || !old.base_urls.is_empty() {
                    service.base_urls.clone_from(&old.base_urls);
                }
                retained.push(service);
            }
            if retained.is_empty() {
                retained.push(service);
            }
            retained
        })
        .collect();

    merged.env = detect_shared_env_urls(&merged.services, config_dir);
    merged.env.extend(existing.env.clone());
    merged.clients = existing
        .clients
        .iter()
        .filter(|client| {
            retained_names.contains(client.target_service.as_str())
                && client
                    .consumer_service
                    .as_deref()
                    .is_none_or(|consumer| retained_names.contains(consumer))
        })
        .cloned()
        .collect();
    merged
}

/// Resolve a configured repository path relative to its workspace TOML.
pub fn workspace_service_path(config_dir: &Path, service: &ServiceConfig) -> PathBuf {
    normalize_absolute_path(&config_dir.join(&service.path))
}

/// Resolve a service's directory inside its configured Git checkout.
pub fn workspace_service_dir(config_dir: &Path, service: &ServiceConfig) -> PathBuf {
    let root = workspace_service_path(config_dir, service);
    match service.normalized_subdir() {
        Some(dir) => root.join(dir),
        None => root,
    }
}

/// Compare canonical repository paths using the platform's path case rules.
pub fn same_repository_path(a: &Path, b: &Path) -> bool {
    path_starts_with_ci(a, b) && path_starts_with_ci(b, a)
}

// A workspace TOML has one environment, so the first service that defines a variable wins.
fn detect_shared_env_urls(
    services: &[ServiceConfig],
    config_dir: &Path,
) -> BTreeMap<String, String> {
    let mut shared = BTreeMap::new();
    for service in services {
        let env = detect_service_env_urls(service, config_dir, WORKTREE_REV, &mut Vec::new());
        for (key, value) in env {
            shared.entry(key).or_insert(value);
        }
    }
    shared
}

// Read the conventional environment files of one service.
fn detect_service_env_urls(
    service: &ServiceConfig,
    config_dir: &Path,
    revision: &str,
    failures: &mut Vec<ExtractionDiagnostic>,
) -> BTreeMap<String, String> {
    let mut env_map = BTreeMap::new();
    let git = service_git(config_dir, service);
    let Some(revision) = resolve_snapshot(&git, revision) else {
        return env_map;
    };
    let scope = service.snapshot_scope();
    let prefix = checkout_prefix(&git, &workspace_service_path(config_dir, service));
    let paths: Vec<_> = [".env.example", ".env.development"]
        .iter()
        .map(|filename| service.scope_path(filename))
        .filter(|path| scope.matches(path))
        .map(|path| format!("{prefix}{path}"))
        .collect();
    let mut sources = read_sources(&git, &service.name, &revision, &paths, failures);
    // The first file that defines a variable wins, so the order of `paths` matters.
    for path in paths {
        let Some(content) = sources.remove(&path) else {
            continue;
        };
        match content {
            Some(raw) => collect_env_urls(&raw, &mut env_map),
            None => failures.push(inference_failure(
                &service.name,
                &revision,
                &path,
                ExtractionStage::Consumer,
                ExtractionFailure::FileReadFailed,
            )),
        }
    }
    env_map
}

// The files of one snapshot that decide inference. A listing that fails is itself a gap.
fn read_sources(
    git: &GitRepo,
    repo: &str,
    revision: &str,
    paths: &[String],
    failures: &mut Vec<ExtractionDiagnostic>,
) -> BTreeMap<String, Option<String>> {
    git.read_present_files(revision, paths).unwrap_or_else(|_| {
        failures.push(inference_failure(
            repo,
            revision,
            ".",
            ExtractionStage::Consumer,
            ExtractionFailure::FileReadFailed,
        ));
        BTreeMap::new()
    })
}

// The directory of a service path below its checkout root, as a Git path prefix.
fn checkout_prefix(git: &GitRepo, dir: &Path) -> String {
    let root = normalize_absolute_path(git.root());
    normalize_absolute_path(dir)
        .strip_prefix(&root)
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty())
        .map_or_else(String::new, |relative| {
            format!("{}/", to_git_posix_path(relative))
        })
}

fn service_git(config_dir: &Path, service: &ServiceConfig) -> GitRepo {
    let path = workspace_service_path(config_dir, service);
    GitRepo::discover(&path).unwrap_or_else(|_| GitRepo::new(path))
}

// Retain only non-secret HTTP URL hints needed for route discovery.
fn collect_env_urls(raw: &str, env_map: &mut BTreeMap<String, String>) {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((raw_key, raw_val)) = trimmed.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().trim_start_matches("export ").trim();
        if key.is_empty() {
            continue;
        }
        let key_upper = key.to_ascii_uppercase();
        if key_upper.contains("SECRET")
            || key_upper.contains("PASSWORD")
            || key_upper.contains("TOKEN")
            || key_upper.contains("KEY")
        {
            continue;
        }
        let val = raw_val.trim().trim_matches('"').trim_matches('\'').trim();
        if let Some(url) = matching_http_url(val) {
            env_map.entry(key.to_string()).or_insert(url);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProducerCatalog {
    name: String,
    prefix: Option<String>,
    canonical_routes: BTreeSet<String>,
}

impl ProducerCatalog {
    fn publishes(&self, path: &str, prefix: Option<&str>) -> bool {
        let key = canonical_route_key(&normalize_relative_path(path, prefix));
        self.canonical_routes
            .iter()
            .any(|route| routes_match(route, &key))
    }

    // Whether a call with an unknown base path may reach one of the routes.
    fn may_publish(&self, path: &str) -> bool {
        self.canonical_routes
            .iter()
            .any(|route| shares_tail(route, path))
    }
}

// Compare as many trailing segments as both paths have.
fn shares_tail(route: &str, path: &str) -> bool {
    let (route, path) = (canonical_route_key(route), canonical_route_key(path));
    let segments = |key: &str| -> Vec<String> {
        key.split('/')
            .filter(|segment| !segment.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let (route_tail, path_tail) = (segments(&route), segments(&path));
    let shared = route_tail.len().min(path_tail.len());
    if shared == 0 {
        // An empty path hides the route, while the root route is only reached by an empty path.
        return path_tail.is_empty();
    }
    routes_match(
        &route_tail[route_tail.len() - shared..].join("/"),
        &path_tail[path_tail.len() - shared..].join("/"),
    )
}

/// Consumer calls that may target any of several producers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientAmbiguity {
    pub consumer: String,
    /// The wrapper, or `None` for calls whose own base URL names no repository.
    pub callee: Option<String>,
    pub candidates: Vec<String>,
    /// First file with such a call, in the inferred consumer revision.
    pub file: String,
    pub revision: String,
}

impl ClientAmbiguity {
    fn remediation(&self) -> &'static str {
        if self.callee.is_some() {
            "Declare the target of this client in a `[[clients]]` entry of a workspace TOML."
        } else {
            "Set the base URL variable to `http://<repository>` in the consumer's `.env.example`, or declare `base_urls` and `[env]` in a workspace TOML."
        }
    }
}

/// A call whose URL a language analyzer resolved without a client mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCall {
    pub file: String,
    pub line: usize,
    pub path: String,
    pub base: NativeBase,
}

/// What the base URL of a [`NativeCall`] says about its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeBase {
    /// It names a service of the workspace.
    Service,
    /// It is not defined, or it is a local development address.
    Unresolved,
    /// It names a host outside the workspace.
    External,
}

/// Says that a report may miss consumers because nothing declares them.
pub const INFERRED_CONSUMERS_NOTICE: &str = "Consumers were inferred without a laine.toml, so some may be missing. Declare the services and their [[clients]] in a laine.toml for a definite result.";

/// Says that nothing outside the repository that Laine was run in was read.
pub const SINGLE_REPOSITORY_NOTICE: &str = "Laine read only this repository, so consumers in other repositories are not reported. Run it from the folder that holds them all, or declare them in a laine.toml.";

/// Says that the scanned folder held no other repository to read.
pub const ONLY_REPOSITORY_NOTICE: &str = "Laine read the only repository it found, so consumers in other repositories are not reported. Run it from the folder that holds them all, or declare them in a laine.toml.";

/// Whether a diagnostic's text is a notice about the whole workspace rather than about one file.
pub fn is_coverage_notice(text: &str) -> bool {
    [
        INFERRED_CONSUMERS_NOTICE,
        SINGLE_REPOSITORY_NOTICE,
        ONLY_REPOSITORY_NOTICE,
    ]
    .contains(&text)
}

/// The error for a request that did not select one API producer. It keeps the candidates when
/// there are several.
pub fn producer_selection_error(config: &WorkspaceConfig, message: String) -> LaineError {
    let producers: BTreeSet<_> = config
        .services
        .iter()
        .filter(|service| service.openapi.is_some() || service.routes.is_some())
        .map(|service| service.name.clone())
        .collect();
    if producers.len() < 2 {
        return LaineError::ConfigInvalid(message);
    }
    LaineError::ProducerSelection {
        message,
        producers: producers.into_iter().collect(),
    }
}

// Marks a call through a wrapper until its producer is known. No repository name has a slash.
const WRAPPER_TARGET: &str = "/";

/// How an ephemeral multi-repo workspace attributes calls: what each producer publishes and,
/// for each consumer, only its own environment and wrappers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attribution {
    producers: Vec<ProducerCatalog>,
    consumers: BTreeMap<String, ConsumerScope>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ConsumerScope {
    env: BTreeMap<String, String>,
    // Each wrapper with the only producer, and its prefix, that publishes all of its routes.
    wrappers: BTreeMap<String, Option<Target>>,
}

// A producer and the prefix that its routes add to a relative path.
type Target = (String, Option<String>);

impl Attribution {
    // Producers of a relative path, with the prefix that makes it match.
    fn publishers(&self, path: &str) -> Vec<Target> {
        self.producers
            .iter()
            .filter_map(|producer| {
                [None, producer.prefix.as_deref()]
                    .into_iter()
                    .find(|prefix| producer.publishes(path, *prefix))
                    .map(|prefix| (producer.name.clone(), prefix.map(str::to_owned)))
            })
            .collect()
    }

    /// Points a call through a wrapper at its producer. Returns `false` when it reaches no other
    /// repository, and the candidates when nothing tells them apart.
    pub fn resolve_call(
        &self,
        consumer: &str,
        service: &mut String,
        path: &mut String,
    ) -> std::result::Result<bool, Vec<String>> {
        let Some(callee) = service.strip_prefix(WRAPPER_TARGET) else {
            return Ok(true);
        };
        let known = self
            .consumers
            .get(consumer)
            .and_then(|scope| scope.wrappers.get(callee)?.clone());
        let publishers = self.publishers(path);
        let expected = known.as_ref().and_then(|(name, _)| {
            publishers
                .iter()
                .find(|(publisher, _)| publisher == name)
                .cloned()
        });
        // A client of the service itself is no evidence of a call to another one.
        let calls_itself = known.as_ref().is_some_and(|(name, _)| name == consumer);
        let (target, prefix) = match (expected, publishers.as_slice()) {
            (Some(expected), _) => expected,
            (None, []) => match known {
                Some(known) => known,
                None => return Ok(false),
            },
            (None, [only]) if !calls_itself => only.clone(),
            _ => return Err(publishers.into_iter().map(|(name, _)| name).collect()),
        };
        *path = normalize_relative_path(path, prefix.as_deref());
        *service = target;
        Ok(service != consumer)
    }
}

// A relative call through a wrapper, found in the text of one source file.
struct WrapperCall {
    callee: String,
    // Not a literal, for a well-known wrapper. Other names need one to look like a client.
    path: Option<String>,
    file: String,
    line: usize,
    // It takes a value a route registration does not give, or no handler.
    is_request: bool,
    // An arrow function returns it, which is rare for a route registration but not impossible.
    may_be_request: bool,
}

/// Infer missing client mappings using the core OpenAPI and Laravel extractors.
pub fn discover_workspace_clients(
    config: &mut WorkspaceConfig,
    config_dir: &Path,
) -> Vec<ClientAmbiguity> {
    discover_workspace_clients_with(config, config_dir, catalog_laravel_routes)
}

/// Infer missing mappings per consumer using the workspace's final names and overrides.
///
/// The callback extracts framework routes from the supplied Git snapshot and returns
/// normalized endpoint paths. OpenAPI contracts are extracted separately by core.
pub fn discover_workspace_clients_with<R: Into<CatalogRoutes>>(
    config: &mut WorkspaceConfig,
    config_dir: &Path,
    framework_routes: impl Fn(&GitRepo, &ServiceConfig, &str, &RouteSourceConfig) -> R,
) -> Vec<ClientAmbiguity> {
    let revisions = &InferenceRevisions::working_tree();
    for (key, value) in detect_shared_env_urls(&config.services, config_dir) {
        config.env.entry(key).or_insert(value);
    }
    let producers: Vec<_> = config
        .services
        .iter()
        .filter(|service| service.openapi.is_some() || service.routes.is_some())
        .map(|service| {
            build_producer_catalog(
                service,
                config_dir,
                revisions,
                &framework_routes,
                &mut Vec::new(),
            )
        })
        .collect();
    if producers.is_empty() {
        return Vec::new();
    }

    let mut ambiguities = Vec::new();
    let mut clients = Vec::new();
    for service in &config.services {
        if service.openapi.is_some() || service.routes.is_some() {
            continue;
        }
        let git = service_git(config_dir, service);
        let revision = resolve_snapshot(&git, &revisions.consumer)
            .unwrap_or_else(|| revisions.consumer.clone());
        let prefix = checkout_prefix(&git, &workspace_service_path(config_dir, service));
        let calls =
            collect_snapshot_wrapper_calls(&git, &revision, service, &prefix).unwrap_or_default();
        let configured = config.clients_for_consumer(&service.name);
        for (callee, calls) in group_by_wrapper(calls) {
            // Existing entries, including legacy global ones, retain their behavior after a scan.
            if configured.iter().any(|client| client.callee == callee) {
                continue;
            }
            let paths: BTreeSet<_> = calls.iter().filter_map(|call| call.path.clone()).collect();
            if paths.is_empty() {
                continue;
            }
            let best = select_best_producers(&producers, &paths, is_known_wrapper(&callee));
            match best.as_slice() {
                [] => {}
                [(producer, prefix)] => clients.push(CustomClientConfig {
                    consumer_service: Some(service.name.clone()),
                    callee,
                    target_service: producer.name.clone(),
                    path_prefix: prefix.map(str::to_owned),
                }),
                _ => {
                    let mut candidates: Vec<_> = best
                        .iter()
                        .map(|(producer, _)| producer.name.clone())
                        .collect();
                    candidates.sort();
                    ambiguities.push(ClientAmbiguity {
                        consumer: service.name.clone(),
                        callee: Some(callee),
                        candidates,
                        file: calls[0].file.clone(),
                        revision: revision.clone(),
                    });
                }
            }
        }
    }

    config.clients.extend(clients);
    ambiguities
}

// Attribute the calls of every service, producers included, from that service's own evidence.
fn attribute_consumers<R: Into<CatalogRoutes>>(
    config: &mut WorkspaceConfig,
    config_dir: &Path,
    revisions: &InferenceRevisions,
    framework_routes: &impl Fn(&GitRepo, &ServiceConfig, &str, &RouteSourceConfig) -> R,
    native_calls: &impl NativeCalls,
    failures: &mut Vec<ExtractionDiagnostic>,
) -> (Attribution, Vec<ClientAmbiguity>) {
    let mut attribution = Attribution {
        producers: config
            .services
            .iter()
            .filter(|service| service.openapi.is_some() || service.routes.is_some())
            .map(|service| {
                build_producer_catalog(service, config_dir, revisions, framework_routes, failures)
            })
            .collect(),
        consumers: BTreeMap::new(),
    };
    let mut gaps = Vec::new();
    for service in &config.services {
        let consumer = service.name.as_str();
        let env = detect_service_env_urls(service, config_dir, &revisions.consumer, failures);
        let scope = attribution
            .consumers
            .entry(consumer.to_owned())
            .or_default();
        scope.env.clone_from(&env);
        if attribution.producers.iter().all(|p| p.name == consumer) {
            continue;
        }

        let git = service_git(config_dir, service);
        let revision = resolve_snapshot(&git, &revisions.consumer)
            .unwrap_or_else(|| revisions.consumer.clone());
        let prefix = checkout_prefix(&git, &workspace_service_path(config_dir, service));
        let mut unread = |failed: bool| {
            if failed {
                failures.push(inference_failure(
                    consumer,
                    &revision,
                    &service.scope_path("."),
                    ExtractionStage::Consumer,
                    ExtractionFailure::FileReadFailed,
                ));
            }
        };
        let calls = collect_snapshot_wrapper_calls(&git, &revision, service, &prefix);
        unread(calls.is_err());
        let native = native_calls(&git, service, &revision, &config.services, &env);
        unread(native.is_err());
        let native = native.unwrap_or_default();

        let mut add_gap = |callee: Option<&str>, file: &str, candidates: Vec<String>| {
            add_ambiguity(
                &mut gaps,
                ClientAmbiguity {
                    consumer: consumer.to_owned(),
                    callee: callee.map(str::to_owned),
                    candidates,
                    file: file.to_owned(),
                    revision: revision.clone(),
                },
            );
        };
        for call in native
            .iter()
            .filter(|call| call.base != NativeBase::Service)
        {
            let candidates = attribution.producers.iter();
            let candidates = candidates.filter(|producer| producer.may_publish(&call.path));
            add_gap(
                None,
                &call.file,
                candidates.map(|p| p.name.clone()).collect(),
            );
        }

        let own = attribution.producers.iter().find(|p| p.name == consumer);
        let registers = |path: &str| own.is_some_and(|own| own.may_publish(path));
        let mut wrappers = BTreeMap::new();
        for (callee, calls) in group_by_wrapper(calls.unwrap_or_default()) {
            // The same call, when its URL was resolved without the wrapper.
            let resolved = |call: &WrapperCall| {
                native.iter().find(|native| {
                    (&native.file, native.line) == (&call.file, call.line)
                        && call
                            .path
                            .as_deref()
                            .is_none_or(|path| shares_tail(&native.path, path))
                })
            };
            // A mapping would override a base URL that already decides, and a service that exposes
            // an API also has routers, which look like clients. Neither is inferred by routes.
            let decided = calls
                .iter()
                .filter_map(&resolved)
                .any(|native| native.base != NativeBase::Unresolved);
            let is_router = own.is_some() && !calls.iter().any(|call| call.is_request);
            if decided || is_router {
                for call in &calls {
                    if let Some(path) = &call.path
                        && resolved(call).is_none()
                        && !(is_router && registers(path) && !call.may_be_request)
                    {
                        let publishers = attribution.publishers(path);
                        let names = publishers.into_iter().map(|(name, _)| name).collect();
                        add_gap(Some(&callee), &call.file, names);
                    }
                }
                continue;
            }
            let target = wrapper_target(&attribution, consumer, &callee, &calls);
            wrappers.insert(callee, (target, calls));
        }

        let scope = attribution
            .consumers
            .entry(consumer.to_owned())
            .or_default();
        for (callee, (target, _)) in &wrappers {
            scope.wrappers.insert(callee.clone(), target.clone());
            if let Some((producer, path_prefix)) = target
                && producer != consumer
            {
                config.clients.push(CustomClientConfig {
                    consumer_service: Some(consumer.to_owned()),
                    callee: callee.clone(),
                    target_service: producer.clone(),
                    path_prefix: path_prefix.clone(),
                });
            }
        }
        for (callee, call) in wrappers
            .iter()
            .flat_map(|(callee, (_, calls))| calls.iter().map(move |call| (callee, call)))
        {
            let Some(mut path) = call.path.clone() else {
                continue;
            };
            let mut target = format!("{WRAPPER_TARGET}{callee}");
            if let Err(candidates) = attribution.resolve_call(consumer, &mut target, &mut path) {
                add_gap(Some(callee), &call.file, candidates);
            }
        }
    }
    (attribution, gaps)
}

// The producer that publishes every known route of a wrapper. Without one, its calls are attributed
// one by one.
fn wrapper_target(
    attribution: &Attribution,
    consumer: &str,
    callee: &str,
    calls: &[WrapperCall],
) -> Option<Target> {
    let published: Vec<_> = calls
        .iter()
        .filter_map(|call| call.path.as_deref())
        .map(|path| attribution.publishers(path))
        .filter(|publishers| !publishers.is_empty())
        .collect();
    let Some(first) = published.first() else {
        // A known wrapper can use the sole backend when it has no statically discoverable routes.
        return match attribution.producers.as_slice() {
            [producer] if is_known_wrapper(callee) && producer.canonical_routes.is_empty() => {
                Some((producer.name.clone(), producer.prefix.clone()))
            }
            _ => None,
        };
    };
    if let Some([own]) = published
        .iter()
        .map(Vec::as_slice)
        .find(|publishers| matches!(publishers, [(only, _)] if only == consumer))
    {
        return Some(own.clone());
    }
    let mut common = first.clone();
    common.retain(|(name, _)| {
        published
            .iter()
            .all(|publishers| publishers.iter().any(|(other, _)| other == name))
    });
    match common.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

// Report each wrapper once, and each file once for the calls without a wrapper. A service is not a
// missing consumer of itself.
fn add_ambiguity(gaps: &mut Vec<ClientAmbiguity>, mut gap: ClientAmbiguity) {
    if gap.candidates.iter().all(|name| *name == gap.consumer) {
        return;
    }
    let known = gaps.iter_mut().find(|known| {
        known.consumer == gap.consumer
            && known.callee == gap.callee
            && (gap.callee.is_some() || known.file == gap.file)
    });
    match known {
        Some(known) => {
            known.candidates.append(&mut gap.candidates);
            known.candidates.sort();
            known.candidates.dedup();
        }
        None => gaps.push(gap),
    }
}

fn group_by_wrapper(calls: Vec<WrapperCall>) -> BTreeMap<String, Vec<WrapperCall>> {
    let mut wrappers: BTreeMap<String, Vec<WrapperCall>> = BTreeMap::new();
    for call in calls {
        wrappers.entry(call.callee.clone()).or_default().push(call);
    }
    wrappers
}

fn inference_failure(
    repo: &str,
    revision: &str,
    file: &str,
    stage: ExtractionStage,
    code: ExtractionFailure,
) -> ExtractionDiagnostic {
    ExtractionDiagnostic {
        repo: repo.to_owned(),
        revision: revision.to_owned(),
        file: file.to_owned(),
        stage,
        code,
        line: None,
        json_pointer: None,
        remediation: code.remediation().to_owned(),
    }
}

// Extract Laravel routes when no language adapters are available.
fn catalog_laravel_routes(
    git: &GitRepo,
    service: &ServiceConfig,
    revision: &str,
    config: &RouteSourceConfig,
) -> Vec<String> {
    if config.framework != RouteFramework::Laravel {
        return Vec::new();
    }
    let Ok(files) = git.list_files(revision) else {
        return Vec::new();
    };
    let selected: BTreeSet<_> = config
        .snapshot_files()
        .into_iter()
        .map(|file| service.scope_path(&file))
        .collect();
    let candidates = files
        .into_iter()
        .filter(|file| selected.contains(file))
        .collect::<Vec<_>>();
    git.read_files_batch(revision, &candidates)
        .unwrap_or_default()
        .into_iter()
        .flat_map(|(file, raw)| {
            extract_laravel_routes(&service.name, &file, &raw, config.prefix.as_deref())
        })
        .map(|route| route.endpoint.normalized_path)
        .collect()
}

// Combine contracts and framework routes from every requested producer snapshot, so a route
// removed between two of them still attributes its callers.
fn build_producer_catalog<R: Into<CatalogRoutes>>(
    service: &ServiceConfig,
    config_dir: &Path,
    revisions: &InferenceRevisions,
    framework_routes: &impl Fn(&GitRepo, &ServiceConfig, &str, &RouteSourceConfig) -> R,
    failures: &mut Vec<ExtractionDiagnostic>,
) -> ProducerCatalog {
    let git = service_git(config_dir, service);
    let mut canonical_routes = BTreeSet::new();
    let mut fail = |revision: &str, file: &str| {
        failures.push(inference_failure(
            &service.name,
            revision,
            file,
            ExtractionStage::ProducerHead,
            ExtractionFailure::FileParseFailed,
        ));
    };

    let snapshots = revisions.producer_in(&git);
    for revision in snapshots.clone() {
        if let Some(openapi_rel) = service.openapi.as_deref() {
            let configured = service.scope_path(&to_git_posix_path(openapi_rel));
            // A snapshot without the spec adds no routes; one that cannot be read is a gap.
            let other = snapshots.iter().find(|other| **other != revision);
            let located =
                OpenApiSnapshot::locate(&git, &revision, &configured, other.unwrap_or(&revision));
            let extraction = located.and_then(|path| {
                path.map(|path| {
                    OpenApiSnapshot::read(&git, &revision, &path)?.extract(
                        &git,
                        &revision,
                        &service.name,
                    )
                })
                .transpose()
            });
            match extraction {
                Ok(Some(extraction)) => {
                    canonical_routes.extend(
                        extraction
                            .contract
                            .endpoints
                            .keys()
                            .map(|ep| canonical_route_key(&ep.normalized_path)),
                    );
                    for (source, _) in &extraction.diagnostics {
                        fail(&revision, &source.file);
                    }
                }
                Ok(None) => {}
                Err(_) => fail(&revision, &configured),
            }
        }

        if let Some(routes) = &service.routes {
            let catalog: CatalogRoutes = framework_routes(&git, service, &revision, routes).into();
            canonical_routes.extend(catalog.paths.iter().map(|path| canonical_route_key(path)));
            for file in &catalog.failed_files {
                fail(&revision, file);
            }
        }
    }

    ProducerCatalog {
        name: service.name.clone(),
        prefix: service
            .routes
            .as_ref()
            .and_then(|routes| routes.prefix.clone()),
        canonical_routes,
    }
}

// Keep all producers tied at the highest positive score.
fn select_best_producers<'a>(
    producers: &'a [ProducerCatalog],
    consumer_paths: &BTreeSet<String>,
    known_wrapper: bool,
) -> Vec<(&'a ProducerCatalog, Option<&'a str>)> {
    let mut best = Vec::new();
    let mut best_hits = 0;
    for producer in producers {
        let count_hits = |prefix| {
            consumer_paths
                .iter()
                .filter(|path| producer.publishes(path, prefix))
                .count()
        };
        let direct_hits = count_hits(None);
        let own_prefix = producer.prefix.as_deref();
        let prefixed_hits = own_prefix.map_or(0, |prefix| count_hits(Some(prefix)));
        let (hits, prefix) = if prefixed_hits > direct_hits {
            (prefixed_hits, own_prefix)
        } else {
            (direct_hits, None)
        };
        if hits > best_hits {
            best_hits = hits;
            best.clear();
        }
        if hits > 0 && hits == best_hits {
            best.push((producer, prefix));
        }
    }

    // A known wrapper can use the sole backend when it has no statically discoverable routes.
    if known_wrapper
        && let [producer] = producers
        && producer.canonical_routes.is_empty()
    {
        best.push((producer, producer.prefix.as_deref()));
    }
    best
}

// Recognize the existing wrappers that can be inferred without any route evidence.
fn is_known_wrapper(callee: &str) -> bool {
    matches!(
        callee,
        "getClient().fetch" | "$fetch" | "apiClient" | "httpClient"
    )
}

// Collect wrapper calls from one snapshot of the service, skipping build output and dependency
// directories. Snapshot reads never follow symlinks or junctions.
fn collect_snapshot_wrapper_calls(
    git: &GitRepo,
    revision: &str,
    service: &ServiceConfig,
    prefix: &str,
) -> Result<Vec<WrapperCall>> {
    let scope = service.snapshot_scope();
    let subdir = service
        .normalized_subdir()
        .map(|dir| format!("{prefix}{}/", dir.trim_end_matches('/')));
    let candidates: Vec<_> = git
        .list_files(revision)?
        .into_iter()
        .filter(|file| {
            let (dirs, name) = file.rsplit_once('/').unwrap_or(("", file));
            // Directory rules apply below the service; explicitly included files are kept.
            let local = match &subdir {
                Some(subdir) => format!("{dirs}/").strip_prefix(subdir).map(str::to_owned),
                None => format!("{dirs}/").strip_prefix(prefix).map(str::to_owned),
            };
            file.starts_with(prefix)
                && is_scannable_ts_source(name)
                && scope.matches(file)
                && !local.is_some_and(|dirs| {
                    dirs.split('/').any(|dir| {
                        dir.starts_with('.')
                            || matches!(
                                dir,
                                "node_modules"
                                    | "dist"
                                    | "build"
                                    | "coverage"
                                    | "vendor"
                                    | "target"
                            )
                    })
                })
        })
        .collect();
    let mut calls = Vec::new();
    for (file, source) in git.read_files_batch(revision, &candidates)? {
        extract_wrapper_calls_from_source(&file, &source, &mut calls);
    }
    Ok(calls)
}

fn is_scannable_ts_source(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".d.ts") {
        return false;
    }
    lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".js")
        || lower.ends_with(".jsx")
        || lower.ends_with(".vue")
        || lower.ends_with(".mjs")
}

// Collect relative calls from known function wrappers and simple HTTP client objects.
fn extract_wrapper_calls_from_source(file: &str, source: &str, out: &mut Vec<WrapperCall>) {
    let newlines: Vec<_> = source.match_indices('\n').map(|(at, _)| at).collect();
    let mut add = |callee: &str, start: usize, arguments: usize| {
        let known = is_known_wrapper(callee);
        let literal = extract_first_relative_path_arg(&source[arguments..]);
        if literal.is_none() && !known {
            return;
        }
        out.push(WrapperCall {
            callee: callee.to_owned(),
            file: file.to_owned(),
            line: newlines.partition_point(|at| *at < start) + 1,
            is_request: known
                || literal
                    .as_ref()
                    .is_some_and(|(_, rest)| is_request(&source[..start], rest)),
            may_be_request: literal
                .as_ref()
                .is_some_and(|(_, rest)| may_be_request(callee, &source[..start], rest)),
            path: literal.map(|(path, _)| path),
        });
    };
    for callee in ["getClient().fetch", "$fetch"] {
        for (start, _) in source.match_indices(callee) {
            if source[..start].ends_with(is_identifier_char) {
                continue;
            }
            add(callee, start, start + callee.len());
        }
    }

    // A custom object name needs a recognized HTTP method and a literal relative path.
    for (dot, _) in source.match_indices('.') {
        let (object, member) = source.split_at(dot);
        let callee = object
            .rsplit(|ch| !is_identifier_char(ch))
            .next()
            .unwrap_or("");
        let before = &object[..object.len() - callee.len()];
        if !callee.starts_with(|ch: char| is_identifier_char(ch) && !ch.is_ascii_digit())
            || before.ends_with('.')
            || matches!(callee, "axios" | "fetch")
        {
            continue;
        }
        let method = member[1..]
            .split(|ch| !is_identifier_char(ch))
            .next()
            .unwrap_or("");
        if method == "fetch" || crate::model::HttpMethod::parse(method).is_some() {
            add(callee, before.len(), dot + 1 + method.len());
        }
    }
}

// A route registration ends with a handler and nobody uses its result, so a call without other
// arguments, with only an options object, or whose value is used is a request.
fn is_request(before: &str, after_path: &str) -> bool {
    let mut depth = 0usize;
    let options_end = after_path.find(|ch| {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ => return depth == 0 && !ch.is_whitespace() && ch != ',',
        }
        false
    });
    let before = before.trim_end();
    options_end.is_some_and(|end| after_path[end..].starts_with(')'))
        || ["await", "return", "=", "["]
            .iter()
            .any(|token| before.ends_with(token))
}

// `(payload) => client.post('/orders', payload)` sends a value, while `(app) => app.post('/orders',
// handler)` and an inline handler register a route.
fn may_be_request(callee: &str, before: &str, after_path: &str) -> bool {
    let Some(head) = before.trim_end().strip_suffix("=>") else {
        return false;
    };
    let mut depth = 0usize;
    let end = after_path.find(|ch| {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' if depth == 0 => return true,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        false
    });
    let arguments = &after_path[..end.unwrap_or(after_path.len())];
    if arguments.contains("=>") || arguments.contains("function") {
        return false;
    }
    // The parameters are in parentheses, maybe before a return type, or a single name.
    let words = |text: &str| -> BTreeSet<String> {
        text.split(|ch| !is_identifier_char(ch))
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let head = head.trim_end();
    let parameters = head
        .rsplit_once('(')
        .and_then(|(_, rest)| rest.split_once(')'))
        .filter(|(_, rest)| rest.is_empty() || rest.trim_start().starts_with(':'))
        .map_or_else(
            || {
                head.rsplit(|ch| !is_identifier_char(ch))
                    .next()
                    .unwrap_or("")
            },
            |(parameters, _)| parameters,
        );
    let mut parameters = words(parameters);
    !parameters.remove(callee) || !parameters.is_disjoint(&words(arguments))
}

// Identify the characters used by simple JavaScript client names.
fn is_identifier_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$')
}

// Return the path and the text that follows its literal.
fn extract_first_relative_path_arg(rest: &str) -> Option<(String, &str)> {
    let bytes = rest.as_bytes();
    let mut i = 0usize;

    // Skip whitespace
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }

    // Optional TypeScript generic type argument `<...>` before `(`
    if bytes.get(i) == Some(&b'<') {
        let mut depth = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'<' => depth += 1,
                b'>' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
    }

    if bytes.get(i) != Some(&b'(') {
        return None;
    }
    i += 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }

    let quote = *bytes.get(i)?;
    if quote != b'\'' && quote != b'"' && quote != b'`' {
        return None;
    }
    i += 1;
    let start = i;
    while i < bytes.len() && bytes[i] != quote {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'\n' {
            return None;
        }
        i += 1;
    }
    if bytes.get(i) != Some(&quote) {
        return None;
    }

    let raw = &rest[start..i];
    if !raw.starts_with('/') || raw.starts_with("//") {
        return None;
    }

    // Strip query string and replace template interpolations `${...}` with `:param`
    let without_query = raw.split('?').next().unwrap_or(raw);
    let mut normalized = String::new();
    let mut cursor = 0usize;
    while let Some(pos) = without_query[cursor..].find("${") {
        normalized.push_str(&without_query[cursor..cursor + pos]);
        normalized.push_str(":param");
        let after_open = cursor + pos + 2;
        let close = without_query[after_open..].find('}')?;
        cursor = after_open + close + 1;
    }
    normalized.push_str(&without_query[cursor..]);
    Some((normalized, &rest[i + 1..]))
}

/// The closest `laine.toml` at or above `cwd`. A file that cannot be loaded is an error, so it
/// is never skipped in favor of another workspace.
pub fn nearest_workspace_config(cwd: &Path) -> Result<Option<(PathBuf, WorkspaceConfig)>> {
    normalize_absolute_path(cwd)
        .ancestors()
        .map(|dir| dir.join("laine.toml"))
        .find(|path| path.symlink_metadata().is_ok())
        .map(|path| WorkspaceConfig::load_from_path(&path).map(|config| (path, config)))
        .transpose()
}

/// Resolves the target workspace configuration file and service repository name from `cwd`,
/// checking explicit flags, ancestor `laine.toml` files, and the named workspace registry.
pub fn resolve_context_from_cwd(
    cwd: &Path,
    explicit_config: Option<&Path>,
    explicit_workspace: Option<&str>,
    explicit_repo: Option<&str>,
    registry_path: &Path,
) -> Result<ResolvedContext> {
    let cwd_abs = normalize_absolute_path(cwd);

    // 1. Explicit `--config`
    if let Some(cfg_path) = explicit_config {
        let cfg = WorkspaceConfig::load_from_path(cfg_path)?;
        let repo_name = require_repo_in_config(cfg_path, &cfg, &cwd_abs, explicit_repo)?;
        return Ok(ResolvedContext {
            config_path: normalize_absolute_path(cfg_path),
            repo_name,
            workspace_name: None,
        });
    }

    // 2. Explicit `--workspace <name>`
    if let Some(ws_name) = explicit_workspace {
        let cfg_path = lookup_registered_workspace(registry_path, ws_name)?;
        let cfg = WorkspaceConfig::load_from_path(&cfg_path)?;
        let repo_name = require_repo_in_config(&cfg_path, &cfg, &cwd_abs, explicit_repo)?;
        return Ok(ResolvedContext {
            config_path: cfg_path,
            repo_name,
            workspace_name: Some(ws_name.to_string()),
        });
    }

    // 3. Walk up ancestors looking for `laine.toml` that owns `cwd`
    nearest_workspace_config(&cwd_abs)?;
    let mut nearest_ancestor_cfg: Option<PathBuf> = None;
    for ancestor in cwd_abs.ancestors() {
        let candidate = ancestor.join("laine.toml");
        if candidate.is_file() {
            if nearest_ancestor_cfg.is_none() {
                nearest_ancestor_cfg = Some(candidate.clone());
            }
            if let Ok(cfg) = WorkspaceConfig::load_from_path(&candidate)
                && let Some(repo_name) =
                    resolve_repo_in_config(&candidate, &cfg, &cwd_abs, explicit_repo)?
            {
                return Ok(ResolvedContext {
                    config_path: candidate,
                    repo_name,
                    workspace_name: None,
                });
            }
        }
    }

    // 4. Match `cwd` against all registered workspaces in `~/.laine/workspaces.toml`
    let registry = WorkspaceRegistry::load_from_path(registry_path)?;
    let mut matches: Vec<ResolvedContext> = Vec::new();
    for (ws_name, cfg_path) in &registry.workspaces {
        if !cfg_path.is_file() {
            continue;
        }
        let Ok(cfg) = WorkspaceConfig::load_from_path(cfg_path) else {
            continue;
        };
        if let Some(repo_name) = resolve_repo_in_config(cfg_path, &cfg, &cwd_abs, explicit_repo)? {
            matches.push(ResolvedContext {
                config_path: cfg_path.clone(),
                repo_name,
                workspace_name: Some(ws_name.clone()),
            });
        }
    }

    if matches.len() == 1 {
        return Ok(matches.remove(0));
    }
    if matches.len() > 1 {
        let ws_names: Vec<&str> = matches
            .iter()
            .filter_map(|m| m.workspace_name.as_deref())
            .collect();
        return Err(LaineError::ConfigInvalid(format!(
            "current directory belongs to multiple workspaces ({}); disambiguate with `--workspace <name>`",
            ws_names.join(", ")
        )));
    }

    // 5. Helpful fallback error
    if let Some(cfg_path) = nearest_ancestor_cfg {
        let cfg = WorkspaceConfig::load_from_path(&cfg_path)?;
        let services: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        return Err(LaineError::ConfigInvalid(format!(
            "found {} but current directory {} does not match any configured service (available: {}; pass `--repo <name>`)",
            cfg_path.display(),
            cwd_abs.display(),
            services.join(", ")
        )));
    }

    Err(LaineError::ConfigInvalid(format!(
        "could not find a Laine workspace for {}. Run `laine init --scan <projects-dir> --workspace <name>` or `laine workspace add <name> <laine.toml>`",
        cwd_abs.display()
    )))
}

/// Resolves a workspace from `cwd` without requiring a target service name.
///
/// Precedence:
/// 1. Explicit `--config` or `--workspace` (never falls back to ephemeral).
/// 2. `laine.toml` in `cwd` (loaded directly) or an ancestor owning `cwd`.
/// 3. `~/.laine/workspaces.toml` registry (ambiguity errors do not fall back).
/// 4. Anti-shadowing barrier: if an ancestor `laine.toml` was found, report its error instead of falling back.
/// 5. Ephemeral single-repo (`GitRepo::discover(&cwd)`).
/// 6. Guarded ephemeral multi-repo (`scan_directory_ephemeral` + in-memory client discovery).
pub fn resolve_workspace_from_cwd<R: Into<CatalogRoutes>>(
    cwd: &Path,
    explicit_config: Option<&Path>,
    explicit_workspace: Option<&str>,
    registry_path: &Path,
    framework_routes: impl Fn(&GitRepo, &ServiceConfig, &str, &RouteSourceConfig) -> R,
) -> Result<ResolvedWorkspace> {
    resolve_workspace_at(
        cwd,
        explicit_config,
        explicit_workspace,
        registry_path,
        &InferenceRevisions::default(),
        framework_routes,
        no_native_calls,
    )
}

/// Like [`resolve_workspace_from_cwd`], inferring ephemeral workspaces from `revisions`.
pub fn resolve_workspace_at<R: Into<CatalogRoutes>>(
    cwd: &Path,
    explicit_config: Option<&Path>,
    explicit_workspace: Option<&str>,
    registry_path: &Path,
    revisions: &InferenceRevisions,
    framework_routes: impl Fn(&GitRepo, &ServiceConfig, &str, &RouteSourceConfig) -> R,
    native_calls: impl NativeCalls,
) -> Result<ResolvedWorkspace> {
    let cwd_abs = normalize_absolute_path(cwd);

    // 1. Explicit `--config` or `--workspace` never falls back to ephemeral.
    // An explicit file resolves relative paths from its target when it is a symlink.
    if let Some(cfg_path) = explicit_config {
        return ResolvedWorkspace::from_file(&normalize_absolute_path(cfg_path), None);
    }
    if let Some(ws_name) = explicit_workspace {
        let cfg_path = lookup_registered_workspace(registry_path, ws_name)?;
        return ResolvedWorkspace::from_file(&cfg_path, Some(ws_name.to_string()));
    }

    // 2. Local `laine.toml` in `cwd` is loaded directly; otherwise walk ancestors.
    let local_cfg = cwd_abs.join("laine.toml");
    if let Some((path, config)) = nearest_workspace_config(&cwd_abs)?
        && path == local_cfg
    {
        return Ok(ResolvedWorkspace::from_loaded_file(&path, None, config));
    }

    let mut nearest_ancestor_cfg: Option<PathBuf> = None;
    for ancestor in cwd_abs.ancestors().skip(1) {
        let candidate = ancestor.join("laine.toml");
        if candidate.is_file() {
            if nearest_ancestor_cfg.is_none() {
                nearest_ancestor_cfg = Some(candidate.clone());
            }
            if let Ok(cfg) = WorkspaceConfig::load_from_path(&candidate)
                && config_owns_cwd(&candidate, &cfg, &cwd_abs)
            {
                return Ok(ResolvedWorkspace::from_loaded_file(&candidate, None, cfg));
            }
        }
    }

    // 3. Registered workspaces in `~/.laine/workspaces.toml`.
    let registry = WorkspaceRegistry::load_from_path(registry_path)?;
    let mut matches: Vec<ResolvedWorkspace> = Vec::new();
    for (ws_name, cfg_path) in &registry.workspaces {
        if !cfg_path.is_file() {
            continue;
        }
        let Ok(cfg) = WorkspaceConfig::load_from_path(cfg_path) else {
            continue;
        };
        if config_owns_cwd(cfg_path, &cfg, &cwd_abs) {
            matches.push(ResolvedWorkspace::from_loaded_file(
                cfg_path,
                Some(ws_name.clone()),
                cfg,
            ));
        }
    }

    if matches.len() == 1 {
        return Ok(matches.remove(0));
    }
    if matches.len() > 1 {
        let ws_names: Vec<&str> = matches
            .iter()
            .filter_map(|m| m.source.workspace_name())
            .collect();
        return Err(LaineError::ConfigInvalid(format!(
            "current directory belongs to multiple workspaces ({}); disambiguate with `--workspace <name>`",
            ws_names.join(", ")
        )));
    }

    // 4. Anti-shadowing barrier: an ancestor `laine.toml` blocks ephemeral fallback.
    if let Some(cfg_path) = nearest_ancestor_cfg {
        let cfg = WorkspaceConfig::load_from_path(&cfg_path)?;
        let services: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        return Err(LaineError::ConfigInvalid(format!(
            "found {} but current directory {} does not match any configured service (available: {})",
            cfg_path.display(),
            cwd_abs.display(),
            services.join(", ")
        )));
    }

    // 5 & 6. Ephemeral single-repo, then guarded ephemeral multi-repo.
    resolve_ephemeral_workspace(&cwd_abs, revisions, framework_routes, native_calls)
}

/// Resolves both a workspace and target service/repository name from `cwd`.
///
/// Precedence:
/// 1. Explicit `--config` or `--workspace` (never falls back to ephemeral).
/// 2. `laine.toml` in `cwd` or ancestors owning `cwd` / `explicit_repo`.
/// 3. `~/.laine/workspaces.toml` registry (ambiguity errors do not fall back).
/// 4. Anti-shadowing barrier: if an ancestor `laine.toml` was found, report its error instead of falling back.
/// 5. Ephemeral single-repo (`GitRepo::discover(&cwd)`).
/// 6. Guarded ephemeral multi-repo (`scan_directory_ephemeral` + in-memory client discovery).
pub fn resolve_target_from_cwd<R: Into<CatalogRoutes>>(
    cwd: &Path,
    explicit_config: Option<&Path>,
    explicit_workspace: Option<&str>,
    explicit_repo: Option<&str>,
    registry_path: &Path,
    framework_routes: impl Fn(&GitRepo, &ServiceConfig, &str, &RouteSourceConfig) -> R,
) -> Result<ResolvedTarget> {
    resolve_target_at(
        cwd,
        explicit_config,
        explicit_workspace,
        explicit_repo,
        registry_path,
        &InferenceRevisions::default(),
        framework_routes,
        no_native_calls,
    )
}

/// Like [`resolve_target_from_cwd`], inferring ephemeral workspaces from `revisions`.
#[allow(clippy::too_many_arguments)]
pub fn resolve_target_at<R: Into<CatalogRoutes>>(
    cwd: &Path,
    explicit_config: Option<&Path>,
    explicit_workspace: Option<&str>,
    explicit_repo: Option<&str>,
    registry_path: &Path,
    revisions: &InferenceRevisions,
    framework_routes: impl Fn(&GitRepo, &ServiceConfig, &str, &RouteSourceConfig) -> R,
    native_calls: impl NativeCalls,
) -> Result<ResolvedTarget> {
    let cwd_abs = normalize_absolute_path(cwd);

    // 1. Explicit `--config` or `--workspace` never falls back to ephemeral.
    if let Some(cfg_path) = explicit_config {
        let target = normalize_absolute_path(cfg_path);
        return explicit_target(cfg_path, &target, &cwd_abs, explicit_repo);
    }
    if let Some(ws_name) = explicit_workspace {
        let cfg_path = lookup_registered_workspace(registry_path, ws_name)?;
        let workspace = ResolvedWorkspace::from_file(&cfg_path, Some(ws_name.to_string()))?;
        let repo_name =
            require_repo_in_config(&cfg_path, &workspace.config, &cwd_abs, explicit_repo)?;
        return Ok(ResolvedTarget {
            workspace,
            repo_name,
        });
    }

    // 2. Walk up ancestors looking for `laine.toml` that owns `cwd` or `explicit_repo`.
    nearest_workspace_config(&cwd_abs)?;
    let mut nearest_ancestor_cfg: Option<PathBuf> = None;
    for ancestor in cwd_abs.ancestors() {
        let candidate = ancestor.join("laine.toml");
        if candidate.is_file() {
            if nearest_ancestor_cfg.is_none() {
                nearest_ancestor_cfg = Some(candidate.clone());
            }
            if let Ok(cfg) = WorkspaceConfig::load_from_path(&candidate)
                && let Some(repo_name) =
                    resolve_repo_in_config(&candidate, &cfg, &cwd_abs, explicit_repo)?
            {
                return Ok(ResolvedTarget {
                    workspace: ResolvedWorkspace::from_loaded_file(&candidate, None, cfg),
                    repo_name,
                });
            }
        }
    }

    // 3. Match `cwd` / `explicit_repo` against all registered workspaces.
    let registry = WorkspaceRegistry::load_from_path(registry_path)?;
    let mut matches: Vec<ResolvedTarget> = Vec::new();
    for (ws_name, cfg_path) in &registry.workspaces {
        if !cfg_path.is_file() {
            continue;
        }
        let Ok(cfg) = WorkspaceConfig::load_from_path(cfg_path) else {
            continue;
        };
        if let Some(repo_name) = resolve_repo_in_config(cfg_path, &cfg, &cwd_abs, explicit_repo)? {
            matches.push(ResolvedTarget {
                workspace: ResolvedWorkspace::from_loaded_file(
                    cfg_path,
                    Some(ws_name.clone()),
                    cfg,
                ),
                repo_name,
            });
        }
    }

    if matches.len() == 1 {
        return Ok(matches.remove(0));
    }
    if matches.len() > 1 {
        let ws_names: Vec<&str> = matches
            .iter()
            .filter_map(|m| m.workspace.source.workspace_name())
            .collect();
        return Err(LaineError::ConfigInvalid(format!(
            "current directory belongs to multiple workspaces ({}); disambiguate with `--workspace <name>`",
            ws_names.join(", ")
        )));
    }

    // 4. Anti-shadowing barrier: an ancestor `laine.toml` blocks ephemeral fallback.
    if let Some(cfg_path) = nearest_ancestor_cfg {
        let cfg = WorkspaceConfig::load_from_path(&cfg_path)?;
        let services: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        let message = format!(
            "found {} but current directory {} does not match any configured service (available: {}; pass `--repo <name>`)",
            cfg_path.display(),
            cwd_abs.display(),
            services.join(", ")
        );
        return Err(producer_selection_error(&cfg, message));
    }

    // 5 & 6. Ephemeral single-repo, then guarded ephemeral multi-repo.
    let workspace =
        resolve_ephemeral_workspace(&cwd_abs, revisions, framework_routes, native_calls)?;
    let repo_name = select_ephemeral_target_repo(&workspace, explicit_repo)?;
    Ok(ResolvedTarget {
        workspace,
        repo_name,
    })
}

// The service is chosen by `cwd` against the directory of the path as given, while relative
// paths are analyzed from the file it points to. The two differ only for a symlinked file.
fn explicit_target(
    given: &Path,
    target: &Path,
    cwd_abs: &Path,
    explicit_repo: Option<&str>,
) -> Result<ResolvedTarget> {
    let workspace = ResolvedWorkspace::from_file(target, None)?;
    let repo_name = require_repo_in_config(given, &workspace.config, cwd_abs, explicit_repo)?;
    Ok(ResolvedTarget {
        workspace,
        repo_name,
    })
}

fn lookup_registered_workspace(registry_path: &Path, ws_name: &str) -> Result<PathBuf> {
    let registry = WorkspaceRegistry::load_from_path(registry_path)?;
    registry.workspaces.get(ws_name).cloned().ok_or_else(|| {
        let known: Vec<&str> = registry.workspaces.keys().map(String::as_str).collect();
        let hint = if known.is_empty() {
            "no workspaces are registered yet (run `laine init --scan <dir> --workspace <name>`)"
                .to_string()
        } else {
            format!("available workspaces: {}", known.join(", "))
        };
        LaineError::ConfigInvalid(format!(
            "workspace '{ws_name}' not found in {} ({hint})",
            registry_path.display()
        ))
    })
}

fn config_dir_for_path(config_path: &Path) -> &Path {
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// True when `cwd` is inside a service declared by the configuration.
pub fn config_owns_cwd(config_path: &Path, config: &WorkspaceConfig, cwd_abs: &Path) -> bool {
    let config_dir = config_dir_for_path(config_path);
    config.services.iter().any(|service| {
        let service_abs = normalize_absolute_path(&workspace_service_dir(config_dir, service));
        path_starts_with_ci(cwd_abs, &service_abs)
    })
}

fn resolve_ephemeral_workspace<R: Into<CatalogRoutes>>(
    cwd_abs: &Path,
    revisions: &InferenceRevisions,
    framework_routes: impl Fn(&GitRepo, &ServiceConfig, &str, &RouteSourceConfig) -> R,
    native_calls: impl NativeCalls,
) -> Result<ResolvedWorkspace> {
    // 4. Ephemeral single-repo when `cwd` is inside a Git checkout.
    if let Ok(git) = GitRepo::discover(cwd_abs) {
        let repo_root = normalize_absolute_path(git.root());
        let mut failures = Vec::new();
        let repo = inspect_snapshot(
            &repo_name(&repo_root),
            &repo_root,
            &git,
            &revisions.producer_in(&git),
            &mut failures,
        );
        let mut config = build_workspace_config(&[repo], &repo_root, false);
        config.env = detect_service_env_urls(
            &config.services[0],
            &repo_root,
            &revisions.consumer,
            &mut failures,
        );
        return Ok(ResolvedWorkspace {
            source: WorkspaceSource::Ephemeral {
                root: repo_root.clone(),
                kind: EphemeralWorkspaceKind::SingleRepo,
            },
            config,
            config_dir: repo_root,
            client_ambiguities: Vec::new(),
            attribution: None,
            inference_failures: failures,
        });
    }
    if GitRepo::new(cwd_abs).is_bare() {
        return Err(LaineError::ConfigInvalid(format!(
            "{} is a bare repository; Laine needs a checkout with a working tree",
            cwd_abs.display()
        )));
    }

    // 5. Guarded ephemeral multi-repo when `cwd` is outside a Git checkout.
    let (repos, mut failures) =
        scan_ephemeral_at(cwd_abs, EphemeralScanLimits::default(), revisions)?;
    if repos.is_empty() {
        return Err(LaineError::ConfigInvalid(format!(
            "could not find a Laine workspace or Git repository in {}. Run `laine init --scan <projects-dir> --workspace <name>` or `laine workspace add <name> <laine.toml>`",
            cwd_abs.display()
        )));
    }

    let mut config = build_workspace_config(&repos, cwd_abs, false);
    // Each consumer reads its own snapshot instead of the shared disk defaults above.
    config.env.clear();
    let (attribution, client_ambiguities) = attribute_consumers(
        &mut config,
        cwd_abs,
        revisions,
        &framework_routes,
        &native_calls,
        &mut failures,
    );
    Ok(ResolvedWorkspace {
        source: WorkspaceSource::Ephemeral {
            root: cwd_abs.to_path_buf(),
            kind: EphemeralWorkspaceKind::MultiRepo,
        },
        config,
        config_dir: cwd_abs.to_path_buf(),
        client_ambiguities,
        attribution: Some(attribution),
        inference_failures: failures,
    })
}

fn select_ephemeral_target_repo(
    workspace: &ResolvedWorkspace,
    explicit_repo: Option<&str>,
) -> Result<String> {
    match workspace.source.ephemeral_kind() {
        Some(EphemeralWorkspaceKind::SingleRepo) => {
            let detected = workspace.config.services.first().ok_or_else(|| {
                LaineError::ConfigInvalid(format!(
                    "no Git repository detected at {}",
                    workspace.config_dir.display()
                ))
            })?;
            if let Some(req) = explicit_repo
                && req != detected.name
            {
                return Err(LaineError::ConfigInvalid(format!(
                    "service '{req}' not found; detected single Git repository '{}' at {}",
                    detected.name,
                    workspace.config_dir.display()
                )));
            }
            Ok(detected.name.clone())
        }
        Some(EphemeralWorkspaceKind::MultiRepo) => {
            if let Some(req) = explicit_repo {
                if let Some(service) = workspace.config.find_service(req) {
                    return Ok(service.name.clone());
                }
                let available: Vec<&str> = workspace
                    .config
                    .services
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect();
                let message = format!(
                    "service '{req}' not found in ephemeral multi-repo workspace at {} (detected: {})",
                    workspace.config_dir.display(),
                    available.join(", ")
                );
                return Err(producer_selection_error(&workspace.config, message));
            }

            let producers: Vec<&str> = workspace
                .config
                .services
                .iter()
                .filter(|s| s.openapi.is_some() || s.routes.is_some())
                .map(|s| s.name.as_str())
                .collect();
            match producers.as_slice() {
                [only] => Ok((*only).to_owned()),
                [_, _, ..] => Err(producer_selection_error(
                    &workspace.config,
                    format!(
                        "multiple API producers detected in {} ({}); disambiguate with `--repo <name>` or `--service <name>`",
                        workspace.config_dir.display(),
                        producers.join(", ")
                    ),
                )),
                [] => {
                    if let [only] = workspace.config.services.as_slice() {
                        return Ok(only.name.clone());
                    }
                    let names: Vec<&str> = workspace
                        .config
                        .services
                        .iter()
                        .map(|s| s.name.as_str())
                        .collect();
                    Err(LaineError::ConfigInvalid(format!(
                        "found multiple repositories in {} ({}) but none expose auto-detectable OpenAPI specs or framework routes; pass `--repo <name>` or create a `laine.toml`",
                        workspace.config_dir.display(),
                        names.join(", ")
                    )))
                }
            }
        }
        None => Err(LaineError::ConfigInvalid(
            "expected an ephemeral workspace source".into(),
        )),
    }
}

// Report a missing match when the caller explicitly selected the workspace.
fn require_repo_in_config(
    config_path: &Path,
    config: &WorkspaceConfig,
    cwd_abs: &Path,
    explicit_repo: Option<&str>,
) -> Result<String> {
    resolve_repo_in_config(config_path, config, cwd_abs, explicit_repo)?.ok_or_else(|| {
        let message = if let Some(repo) = explicit_repo {
            format!("service '{repo}' not found in {}", config_path.display())
        } else {
            format!(
                "current directory {} is not inside any service declared in {}",
                cwd_abs.display(),
                config_path.display(),
            )
        };
        producer_selection_error(config, message)
    })
}

// Choose the deepest matching service and reject ties unless a service was specified.
fn resolve_repo_in_config(
    config_path: &Path,
    config: &WorkspaceConfig,
    cwd_abs: &Path,
    explicit_repo: Option<&str>,
) -> Result<Option<String>> {
    if let Some(repo) = explicit_repo {
        return Ok(config
            .find_service(repo)
            .map(|service| service.name.clone()));
    }

    let config_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut best_depth = 0;
    let mut best_matches = Vec::new();
    for service in &config.services {
        let service_abs = normalize_absolute_path(&workspace_service_dir(config_dir, service));
        if path_starts_with_ci(cwd_abs, &service_abs) {
            let depth = service_abs.components().count();
            if depth > best_depth {
                best_depth = depth;
                best_matches.clear();
            }
            if depth == best_depth {
                best_matches.push(service.name.as_str());
            }
        }
    }

    if best_matches.len() > 1 {
        let message = format!(
            "current directory {} matches multiple services ({}) in {}; disambiguate with '--repo <name>'",
            cwd_abs.display(),
            best_matches.join(", "),
            config_path.display(),
        );
        return Err(producer_selection_error(config, message));
    }
    Ok(best_matches.first().map(|name| (*name).to_owned()))
}

// Files that decide what a repository exposes or consumes.
const OPENAPI_CANDIDATES: &[&str] = &[
    "openapi.yaml",
    "openapi.yml",
    "openapi.json",
    "swagger.yaml",
    "swagger.yml",
    "swagger.json",
    "docs/openapi.yaml",
    "docs/openapi.yml",
    "docs/openapi.json",
];
const PROJECT_MARKERS: &[&str] = &[
    "artisan",
    "routes/api.php",
    "routes/web.php",
    "package.json",
    "pyproject.toml",
    "requirements.txt",
    "nuxt.config.ts",
    "nuxt.config.js",
];

// Describe the repository as it is in the working tree.
fn inspect_git_repo(
    name: &str,
    path: &Path,
    failures: &mut Vec<ExtractionDiagnostic>,
) -> DiscoveredRepo {
    let git = GitRepo::discover(path).unwrap_or_else(|_| GitRepo::new(path));
    inspect_snapshot(name, path, &git, &[WORKTREE_REV.to_owned()], failures)
}

// Detect sources from the first revision that has them, without following links.
fn inspect_snapshot(
    name: &str,
    path: &Path,
    git: &GitRepo,
    revisions: &[String],
    failures: &mut Vec<ExtractionDiagnostic>,
) -> DiscoveredRepo {
    let prefix = checkout_prefix(git, path);
    let candidates: Vec<String> = OPENAPI_CANDIDATES
        .iter()
        .chain(PROJECT_MARKERS)
        .map(|file| format!("{prefix}{file}"))
        .collect();
    let mut openapi = None;
    let mut snapshots: Vec<BTreeMap<String, String>> = Vec::new();
    for revision in revisions {
        let sources = read_sources(git, name, revision, &candidates, failures);
        // Presence selects the spec; the analysis reports one it cannot read.
        openapi = openapi.or_else(|| {
            OPENAPI_CANDIDATES
                .iter()
                .find(|file| sources.contains_key(&format!("{prefix}{file}")))
                .map(PathBuf::from)
        });
        let mut readable = BTreeMap::new();
        for (file, content) in sources {
            let marker = file.strip_prefix(&prefix).unwrap_or(&file);
            if !PROJECT_MARKERS.contains(&marker) {
                continue;
            }
            let failure = match &content {
                None => Some(ExtractionFailure::FileReadFailed),
                Some(raw)
                    if marker == "package.json"
                        && serde_json::from_str::<serde_json::Value>(raw).is_err() =>
                {
                    Some(ExtractionFailure::FileParseFailed)
                }
                Some(_) => None,
            };
            if let Some(code) = failure {
                failures.push(inference_failure(
                    name,
                    revision,
                    &file,
                    ExtractionStage::ProducerHead,
                    code,
                ));
            }
            readable.insert(marker.to_owned(), content.unwrap_or_default());
        }
        snapshots.push(readable);
    }

    let (framework, route_files, route_prefix) = snapshots
        .iter()
        .map(detect_backend_framework)
        .find(|(framework, ..)| framework.is_some())
        .unwrap_or((None, Vec::new(), None));
    let empty = BTreeMap::new();
    let detected_kind = describe_detected_kind(
        snapshots.first().unwrap_or(&empty),
        framework,
        openapi.is_some(),
    );

    DiscoveredRepo {
        name: name.to_string(),
        path: normalize_absolute_path(path),
        framework,
        route_files,
        route_prefix,
        openapi,
        detected_kind,
    }
}

// Detects the framework and route configuration from project files.
fn detect_backend_framework(
    files: &BTreeMap<String, String>,
) -> (Option<RouteFramework>, Vec<PathBuf>, Option<String>) {
    // 1. Laravel (PHP)
    let has_api_routes = files.contains_key("routes/api.php");
    let has_web_routes = files.contains_key("routes/web.php");
    if files.contains_key("artisan") || has_api_routes {
        if has_api_routes {
            return (
                Some(RouteFramework::Laravel),
                vec![PathBuf::from("routes/api.php")],
                Some("/api".to_string()),
            );
        }
        if has_web_routes {
            return (
                Some(RouteFramework::Laravel),
                vec![PathBuf::from("routes/web.php")],
                None,
            );
        }
        return (Some(RouteFramework::Laravel), Vec::new(), None);
    }

    // 2. Express and Fastify (Node/TS)
    if let Some(raw_pkg) = files.get("package.json")
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(raw_pkg)
    {
        // Look for frameworks in production dependencies first.
        for group in ["dependencies", "devDependencies"] {
            for (package, framework) in [
                ("express", RouteFramework::Express),
                ("fastify", RouteFramework::Fastify),
            ] {
                if json.get(group).and_then(|deps| deps.get(package)).is_some() {
                    return (Some(framework), Vec::new(), None);
                }
            }
        }
    }

    // 3. Python (FastAPI / Flask)
    let mut py_manifest = String::new();
    if let Some(s) = files.get("pyproject.toml") {
        py_manifest.push_str(s);
        py_manifest.push('\n');
    }
    if let Some(s) = files.get("requirements.txt") {
        py_manifest.push_str(s);
    }
    if !py_manifest.is_empty() {
        let lower = py_manifest.to_ascii_lowercase();
        if lower.contains("fastapi") {
            return (Some(RouteFramework::FastApi), Vec::new(), None);
        }
        if lower.contains("flask") {
            return (Some(RouteFramework::Flask), Vec::new(), None);
        }
    }

    (None, Vec::new(), None)
}

// Labels the discovered producer or consumer for the workspace scan.
fn describe_detected_kind(
    files: &BTreeMap<String, String>,
    framework: Option<RouteFramework>,
    has_openapi: bool,
) -> String {
    let mut parts = Vec::new();
    if has_openapi {
        parts.push("OpenAPI");
    }
    if let Some(fw) = framework {
        parts.push(match fw {
            RouteFramework::Laravel => "Laravel API",
            RouteFramework::Express => "Express API",
            RouteFramework::Fastify => "Fastify API",
            RouteFramework::FastApi => "FastAPI",
            RouteFramework::Flask => "Flask API",
        });
    }
    if !parts.is_empty() {
        return parts.join(" + ");
    }

    if files.contains_key("nuxt.config.ts") || files.contains_key("nuxt.config.js") {
        return "Nuxt/TS consumer".to_string();
    }
    if files.contains_key("package.json") {
        return "TS/JS consumer".to_string();
    }
    if files.contains_key("pyproject.toml") || files.contains_key("requirements.txt") {
        return "Python consumer".to_string();
    }
    "Git repository".to_string()
}

pub fn normalize_absolute_path(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    strip_windows_verbatim_prefix(&resolved)
}

// Convierte rutas de unidad y UNC de Windows sin perder la raíz del recurso compartido.
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let Some(stripped) = path.to_str().and_then(|raw| raw.strip_prefix(r"\\?\")) else {
        return path.to_path_buf();
    };
    if let Some((prefix, tail)) = stripped.split_once('\\')
        && prefix.eq_ignore_ascii_case("UNC")
    {
        return PathBuf::from(format!(r"\\{tail}"));
    }
    if stripped.as_bytes().get(1) == Some(&b':') {
        return PathBuf::from(stripped);
    }
    path.to_path_buf()
}

fn path_starts_with_ci(path: &Path, prefix: &Path) -> bool {
    if cfg!(windows) {
        let p_comps: Vec<String> = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        let pre_comps: Vec<String> = prefix
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        p_comps.len() >= pre_comps.len() && p_comps[..pre_comps.len()] == pre_comps[..]
    } else {
        path.starts_with(prefix)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::*;
    use crate::config::ServiceConfig;

    fn init_git_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        let status = Command::new("git")
            .current_dir(dir)
            .args(["init", "-b", "main"])
            .status()
            .expect("git init should run");
        assert!(status.success());
    }

    #[test]
    fn scans_directory_and_detects_laravel_openapi_express_fastapi_and_nuxt_repos() {
        let tmp = std::env::temp_dir().join(format!("laine-ws-scan-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // 1. Laravel repo
        let laravel = tmp.join("orders-api");
        init_git_repo(&laravel);
        fs::write(laravel.join("artisan"), "#!/usr/bin/env php\n").unwrap();
        fs::create_dir_all(laravel.join("routes")).unwrap();
        fs::write(laravel.join("routes/api.php"), "<?php\n").unwrap();

        // 2. Nuxt / TS consumer repo
        let nuxt = tmp.join("storefront-web");
        init_git_repo(&nuxt);
        fs::write(nuxt.join("nuxt.config.ts"), "export default {}\n").unwrap();
        fs::write(nuxt.join("package.json"), r#"{"name": "storefront"}"#).unwrap();

        // 3. OpenAPI + Express repo
        let express = tmp.join("billing-api");
        init_git_repo(&express);
        fs::write(
            express.join("package.json"),
            r#"{"dependencies": {"express": "^4.19.0"}}"#,
        )
        .unwrap();
        fs::write(express.join("openapi.yaml"), "openapi: 3.0.3\npaths: {}\n").unwrap();

        // 4. Python FastAPI repo
        let fastapi = tmp.join("ml-service");
        init_git_repo(&fastapi);
        fs::write(
            fastapi.join("pyproject.toml"),
            "[project]\ndependencies = [\"fastapi\"]\n",
        )
        .unwrap();

        // 5. Non-git directory should be ignored
        fs::create_dir_all(tmp.join("random-notes")).unwrap();

        let repos = scan_directory(&tmp).expect("scan_directory should succeed");
        let names: Vec<&str> = repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["billing-api", "ml-service", "orders-api", "storefront-web"]
        );

        let lar = repos.iter().find(|r| r.name == "orders-api").unwrap();
        assert_eq!(lar.framework, Some(RouteFramework::Laravel));
        assert_eq!(lar.route_files, vec![PathBuf::from("routes/api.php")]);
        assert_eq!(lar.route_prefix.as_deref(), Some("/api"));

        let exp = repos.iter().find(|r| r.name == "billing-api").unwrap();
        assert_eq!(exp.framework, Some(RouteFramework::Express));
        assert_eq!(exp.openapi, Some(PathBuf::from("openapi.yaml")));

        let py = repos.iter().find(|r| r.name == "ml-service").unwrap();
        assert_eq!(py.framework, Some(RouteFramework::FastApi));

        let fe = repos.iter().find(|r| r.name == "storefront-web").unwrap();
        assert_eq!(fe.framework, None);
        assert_eq!(fe.openapi, None);

        let _ = fs::remove_dir_all(&tmp);
    }

    // Verifica que se conserva la raíz UNC y que el nombre es un componente portable.
    #[test]
    fn preserves_windows_unc_roots_and_validates_workspace_names() {
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\config.toml")),
            PathBuf::from(r"\\server\share\config.toml")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\C:\configs\laine.toml")),
            PathBuf::from(r"C:\configs\laine.toml")
        );
        for name in [
            "",
            "..",
            "../outside",
            r"parent\child",
            "C:bad",
            "NUL.log",
            "COM1",
            "ends.",
        ] {
            assert!(validate_workspace_name(name).is_err(), "{name}");
        }
        assert!(validate_workspace_name("equipo-api.v2").is_ok());
    }

    #[test]
    fn resolves_isolated_workspaces_from_shared_projects_folder() {
        let tmp =
            std::env::temp_dir().join(format!("laine-ws-resolve-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Two unrelated ecosystems living in the exact same parent directory
        let projects = tmp.join("Projects");
        let eco_a_api = projects.join("eco-a-api");
        let eco_a_web = projects.join("eco-a-web");
        let eco_b_api = projects.join("eco-b-api");
        let eco_b_web = projects.join("eco-b-web");
        for dir in [&eco_a_api, &eco_a_web, &eco_b_api, &eco_b_web] {
            init_git_repo(dir);
        }
        let nested_dir = eco_a_api.join("routes");
        fs::create_dir_all(&nested_dir).unwrap();

        let cfg_a_path = tmp.join("laine.eco-a.toml");
        WorkspaceConfig {
            version: 1,
            services: vec![
                ServiceConfig {
                    subdir: None,
                    include: Vec::new(),
                    name: "eco-a-api".into(),
                    path: eco_a_api.clone(),
                    openapi: None,
                    routes: None,
                    base_urls: Vec::new(),
                },
                ServiceConfig {
                    subdir: None,
                    include: Vec::new(),
                    name: "eco-a-web".into(),
                    path: eco_a_web.clone(),
                    openapi: None,
                    routes: None,
                    base_urls: Vec::new(),
                },
            ],
            clients: Vec::new(),
            env: Default::default(),
            policy: Default::default(),
            cache_path: None,
        }
        .save_to_path(&cfg_a_path)
        .unwrap();

        let cfg_b_path = tmp.join("laine.eco-b.toml");
        WorkspaceConfig {
            version: 1,
            services: vec![
                ServiceConfig {
                    subdir: None,
                    include: Vec::new(),
                    name: "eco-b-api".into(),
                    path: eco_b_api.clone(),
                    openapi: None,
                    routes: None,
                    base_urls: Vec::new(),
                },
                ServiceConfig {
                    subdir: None,
                    include: Vec::new(),
                    name: "eco-b-web".into(),
                    path: eco_b_web.clone(),
                    openapi: None,
                    routes: None,
                    base_urls: Vec::new(),
                },
            ],
            clients: Vec::new(),
            env: Default::default(),
            policy: Default::default(),
            cache_path: None,
        }
        .save_to_path(&cfg_b_path)
        .unwrap();

        let registry_path = tmp.join("home").join("workspaces.toml");
        let mut reg = WorkspaceRegistry::empty();
        reg.register("eco-a", cfg_a_path.clone(), false).unwrap();
        reg.register("eco-b", cfg_b_path.clone(), false).unwrap();
        reg.save_to_path(&registry_path).unwrap();

        // Running from a subdirectory inside eco-a-api resolves eco-a + eco-a-api automatically
        let ctx_a =
            resolve_context_from_cwd(&nested_dir, None, None, None, &registry_path).unwrap();
        assert_eq!(ctx_a.repo_name, "eco-a-api");
        assert_eq!(ctx_a.workspace_name.as_deref(), Some("eco-a"));

        // Running from eco-b-api resolves eco-b + eco-b-api automatically
        let ctx_b = resolve_context_from_cwd(&eco_b_api, None, None, None, &registry_path).unwrap();
        assert_eq!(ctx_b.repo_name, "eco-b-api");
        assert_eq!(ctx_b.workspace_name.as_deref(), Some("eco-b"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reports_ambiguity_when_repo_belongs_to_multiple_workspaces_and_allows_explicit_selection() {
        let tmp = std::env::temp_dir().join(format!("laine-ws-ambig-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let shared_api = tmp.join("shared-api");
        init_git_repo(&shared_api);

        let cfg1 = tmp.join("ws1.toml");
        let cfg2 = tmp.join("ws2.toml");
        for cfg_path in [&cfg1, &cfg2] {
            WorkspaceConfig {
                version: 1,
                services: vec![ServiceConfig {
                    subdir: None,
                    include: Vec::new(),
                    name: "shared-api".into(),
                    path: shared_api.clone(),
                    openapi: None,
                    routes: None,
                    base_urls: Vec::new(),
                }],
                clients: Vec::new(),
                env: Default::default(),
                policy: Default::default(),
                cache_path: None,
            }
            .save_to_path(cfg_path)
            .unwrap();
        }

        let registry_path = tmp.join("workspaces.toml");
        let mut reg = WorkspaceRegistry::empty();
        reg.register("ws1", cfg1.clone(), false).unwrap();
        reg.register("ws2", cfg2.clone(), false).unwrap();
        reg.save_to_path(&registry_path).unwrap();

        let err = resolve_context_from_cwd(&shared_api, None, None, None, &registry_path)
            .unwrap_err()
            .to_string();
        assert!(err.contains("ws1") && err.contains("ws2"));

        let explicit =
            resolve_context_from_cwd(&shared_api, None, Some("ws2"), None, &registry_path).unwrap();
        assert_eq!(explicit.workspace_name.as_deref(), Some("ws2"));
        assert_eq!(explicit.repo_name, "shared-api");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    // Verify that discovery keeps the base path and omits credentials.
    fn build_workspace_config_detects_env_urls_and_maps_custom_clients_to_matching_producer() {
        let tmp =
            std::env::temp_dir().join(format!("laine-ws-autodetect-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Producer 1: unrelated Laravel API
        let other_api = tmp.join("other-api");
        init_git_repo(&other_api);
        fs::write(other_api.join("artisan"), "#!/usr/bin/env php\n").unwrap();
        fs::create_dir_all(other_api.join("routes")).unwrap();
        fs::write(
            other_api.join("routes/api.php"),
            "<?php\nRoute::get('/other/ping', 'PingController@ping');\n",
        )
        .unwrap();

        // Producer 2: target Laravel API with optional param route
        let orders_api = tmp.join("orders-api");
        init_git_repo(&orders_api);
        fs::write(orders_api.join("artisan"), "#!/usr/bin/env php\n").unwrap();
        fs::create_dir_all(orders_api.join("routes")).unwrap();
        fs::write(
            orders_api.join("routes/api.php"),
            "<?php\nRoute::post('shop/{action}/{param?}', [Shop::class, 'action']);\nRoute::post('/refresh_session', 'Auth@refresh');\n",
        )
        .unwrap();

        // Consumer: Nuxt/TS storefront with .env.example URL + custom wrapper `getClient().fetch`
        let storefront = tmp.join("storefront-web");
        init_git_repo(&storefront);
        fs::write(storefront.join("nuxt.config.ts"), "export default {}\n").unwrap();
        fs::write(
            storefront.join(".env.example"),
            "# comment\nNUXT_PUBLIC_API=https://example:FICTITIOUS_PASSWORD@api.orders.local:8443/api?sig=FICTITIOUS_SIGNATURE#FICTITIOUS_FRAGMENT\nRECAPTCHA_KEY=secret-should-be-ignored\nEMPTY_URL=\n",
        )
        .unwrap();
        fs::create_dir_all(storefront.join("app/services")).unwrap();
        fs::write(
            storefront.join("app/services/auth.ts"),
            r#"export function login() {
  return getClient().fetch<LoginResp>('/shop/loginShop', { method: 'POST' });
}
export function reset() {
  return getClient().fetch('/refresh_session', { method: 'POST' });
}
"#,
        )
        .unwrap();

        let repos = scan_directory(&tmp).expect("scan should succeed");
        let mut cfg = build_workspace_config(&repos, &tmp, false);
        assert!(discover_workspace_clients(&mut cfg, &tmp).is_empty());

        assert_eq!(
            cfg.env.get("NUXT_PUBLIC_API").map(String::as_str),
            Some("https://api.orders.local:8443/api")
        );
        assert!(!cfg.env.contains_key("RECAPTCHA_KEY"));
        let config_path = tmp.join("laine.toml");
        cfg.save_to_path(&config_path).unwrap();
        let raw = fs::read_to_string(config_path).unwrap();
        assert!(!raw.contains("FICTITIOUS_"));

        assert_eq!(
            cfg.clients.len(),
            1,
            "expected 1 auto-detected client: {:?}",
            cfg.clients
        );
        assert_eq!(cfg.clients[0].callee, "getClient().fetch");
        assert_eq!(
            cfg.clients[0].consumer_service.as_deref(),
            Some("storefront-web")
        );
        assert_eq!(cfg.clients[0].target_service, "orders-api");
        assert_eq!(cfg.clients[0].path_prefix.as_deref(), Some("/api"));

        let _ = fs::remove_dir_all(&tmp);
    }

    // Checks that a development dependency on Express does not hide a production dependency on Fastify.
    #[test]
    fn explicit_config_selects_by_its_given_directory_and_loads_its_target() {
        let tmp = TempTestDir::new("explicit-target");
        // Two copies stand for a link and the file it points to.
        let [given, target] = ["links", "real"].map(|name| {
            let dir = tmp.path().join(name);
            fs::create_dir_all(dir.join("api")).unwrap();
            let config = dir.join("laine.toml");
            fs::write(
                &config,
                "version = 1\n\n[[services]]\nname = \"api\"\npath = \"api\"\n",
            )
            .unwrap();
            config
        });
        let cwd = normalize_absolute_path(&given.with_file_name("api"));
        let base = normalize_absolute_path(target.parent().unwrap());

        for repo in [None, Some("api")] {
            let selected = explicit_target(&given, &target, &cwd, repo).unwrap();
            assert_eq!(selected.repo_name, "api");
            assert_eq!(selected.workspace.config_dir, base);
        }
        let outside = normalize_absolute_path(&target.with_file_name("api"));
        assert!(explicit_target(&given, &target, &outside, None).is_err());
        assert!(explicit_target(&given, &target, &outside, Some("api")).is_ok());
    }

    #[test]
    fn detects_production_backend_before_development_backend() {
        let files = BTreeMap::from([(
            "package.json".to_owned(),
            r#"{"dependencies":{"fastify":"^5"},"devDependencies":{"express":"^5"}}"#.to_owned(),
        )]);
        assert_eq!(
            detect_backend_framework(&files),
            (Some(RouteFramework::Fastify), Vec::new(), None)
        );
    }

    // Verify that edits preserve overrides and prune mappings for removed repositories.
    #[test]
    fn infers_common_parent_dir_and_merges_workspace_edits_preserving_customizations() {
        let tmp = std::env::temp_dir().join(format!("laine-ws-merge-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let projects = tmp.join("Projects");
        fs::create_dir_all(&projects).unwrap();

        let backend = projects.join("orders-api");
        init_git_repo(&backend);
        fs::write(backend.join("artisan"), "#!/usr/bin/env php\n").unwrap();
        fs::create_dir_all(backend.join("routes")).unwrap();
        fs::write(
            backend.join("routes/api.php"),
            "<?php\nRoute::post('shop/{action}/{param?}', [Shop::class, 'action']);\n",
        )
        .unwrap();

        let old_fe = projects.join("storefront-v1");
        init_git_repo(&old_fe);

        let new_fe = projects.join("storefront-v2");
        init_git_repo(&new_fe);
        fs::write(new_fe.join("nuxt.config.ts"), "export default {}\n").unwrap();
        fs::create_dir_all(new_fe.join("app/services")).unwrap();
        fs::write(
            new_fe.join("app/services/auth.ts"),
            "export const login = () => getClient().fetch('/shop/loginShop', { method: 'POST' });\n",
        )
        .unwrap();

        let cfg_path = tmp.join("configs").join("shop.toml");
        let existing = WorkspaceConfig {
            version: 1,
            services: vec![
                ServiceConfig {
                    subdir: None,
                    include: Vec::new(),
                    name: "orders-api".into(),
                    path: backend.clone(),
                    openapi: Some("openapi.yaml".into()),
                    routes: Some(RouteSourceConfig {
                        framework: RouteFramework::Laravel,
                        files: vec!["routes/api.php".into()],
                        prefix: Some("/api".into()),
                    }),
                    base_urls: vec!["https://custom.internal".into()],
                },
                ServiceConfig {
                    subdir: None,
                    include: Vec::new(),
                    name: "storefront-v1".into(),
                    path: old_fe.clone(),
                    openapi: None,
                    routes: None,
                    base_urls: Vec::new(),
                },
            ],
            clients: vec![CustomClientConfig {
                consumer_service: None,
                callee: "legacyClient".into(),
                target_service: "storefront-v1".into(),
                path_prefix: None,
            }],
            env: BTreeMap::from([("MANUAL_URL".into(), "https://manual.local".into())]),
            policy: PolicyConfig {
                fail_on: Severity::Critical,
                ignore_endpoints: vec!["/health".into()],
                fail_on_unresolved: true,
            },
            cache_path: Some(".cache/custom.sqlite".into()),
        };

        let inferred =
            infer_workspace_scan_dir(&existing, &cfg_path).expect("should infer parent dir");
        assert_eq!(
            normalize_absolute_path(&inferred),
            normalize_absolute_path(&projects)
        );

        let discovered = scan_directory(&projects).unwrap();
        let selected: Vec<DiscoveredRepo> = discovered
            .into_iter()
            .filter(|r| r.name == "orders-api" || r.name == "storefront-v2")
            .collect();

        let config_dir = tmp.join("configs");
        let mut merged = merge_workspace_config(&existing, &selected, &config_dir);
        assert!(discover_workspace_clients(&mut merged, &config_dir).is_empty());
        assert_eq!(merged.policy.fail_on, Severity::Critical);
        assert_eq!(merged.policy.ignore_endpoints, vec!["/health".to_string()]);
        assert_eq!(merged.cache_path, Some(".cache/custom.sqlite".into()));
        assert_eq!(
            merged.env.get("MANUAL_URL").map(String::as_str),
            Some("https://manual.local")
        );

        let kept_backend = merged.find_service("orders-api").unwrap();
        assert_eq!(kept_backend.openapi, Some("openapi.yaml".into()));
        assert_eq!(kept_backend.base_urls, vec!["https://custom.internal"]);
        assert!(merged.find_service("storefront-v1").is_none());
        assert!(merged.find_service("storefront-v2").is_some());

        // Stale client pointing to removed storefront-v1 should be pruned, while new storefront-v2 client is auto-detected
        assert!(!merged.clients.iter().any(|c| c.callee == "legacyClient"));
        assert!(merged.clients.iter().any(|c| {
            c.callee == "getClient().fetch"
                && c.target_service == "orders-api"
                && c.path_prefix.as_deref() == Some("/api")
        }));

        let _ = fs::remove_dir_all(&tmp);
    }

    // A replacement repository with the same folder name must not inherit overrides.
    #[test]
    fn workspace_edit_does_not_transfer_overrides_to_a_same_named_repository() {
        let tmp = std::env::temp_dir().join(format!("laine-ws-path-test-{}", std::process::id()));
        let old = tmp.join("old/backend");
        let new = tmp.join("new/backend");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        let existing = WorkspaceConfig::parse_toml(
            r#"
version = 1

[[services]]
name = "backend"
path = "old/backend"
openapi = "manual.yaml"
base_urls = ["https://old.example"]

[[clients]]
callee = "legacyApi"
target_service = "backend"
"#,
        )
        .unwrap();

        let kept = merge_workspace_config(&existing, &[inspect_repo_path(&old)], &tmp);
        assert_eq!(kept.services, existing.services);
        assert_eq!(kept.clients, existing.clients);

        let replaced = merge_workspace_config(&existing, &[inspect_repo_path(&new)], &tmp);
        assert_eq!(replaced.services[0].name, "backend");
        assert_eq!(replaced.services[0].openapi, None);
        assert!(replaced.services[0].base_urls.is_empty());
        assert!(replaced.clients.is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }

    // Confirm that committed producer routes take precedence over local changes.
    #[test]
    fn autodetects_correct_producer_from_head_even_when_worktree_renames_route() {
        let tmp =
            std::env::temp_dir().join(format!("laine-ws-head-catalog-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let commit_all = |dir: &Path| {
            for args in [
                vec!["config", "user.name", "Laine Test"],
                vec!["config", "user.email", "test@laine.local"],
                vec!["add", "."],
                vec!["commit", "-m", "init"],
            ] {
                let status = Command::new("git")
                    .current_dir(dir)
                    .args(&args)
                    .status()
                    .expect("git should run");
                assert!(status.success());
            }
        };

        // Producer 1 (competing backend): also exposes `shop/{action}`
        let billing = tmp.join("billing-api");
        init_git_repo(&billing);
        fs::write(billing.join("artisan"), "#!/usr/bin/env php\n").unwrap();
        fs::create_dir_all(billing.join("routes")).unwrap();
        fs::write(
            billing.join("routes/api.php"),
            "<?php\nRoute::post('shop/{action}', [Billing::class, 'action']);\n",
        )
        .unwrap();
        commit_all(&billing);

        // Producer 2 (true backend): exposes `shop/{action}/{param?}`, `site/{action}/{param?}`, `/refresh_session`
        let web = tmp.join("orders-api");
        init_git_repo(&web);
        fs::write(web.join("artisan"), "#!/usr/bin/env php\n").unwrap();
        fs::create_dir_all(web.join("routes")).unwrap();
        fs::write(
            web.join("routes/api.php"),
            "<?php\nRoute::post('shop/{action}/{param?}', [Shop::class, 'action']);\nRoute::post('site/{action}/{param?}', [Site::class, 'action']);\nRoute::post('/refresh_session', 'Auth@refresh');\n",
        )
        .unwrap();
        commit_all(&web);

        // Simulate uncommitted breaking rename in orders-api's working tree
        fs::write(
            web.join("routes/api.php"),
            "<?php\nRoute::post('shop2/{action}/{param?}', [Shop::class, 'action']);\nRoute::post('site/{action}/{param?}', [Site::class, 'action']);\nRoute::post('/refresh_session', 'Auth@refresh');\n",
        )
        .unwrap();

        // Consumer calls 3 `/shop/*` routes + `/site/getPriceList` + `/refresh_session`
        let storefront = tmp.join("storefront");
        init_git_repo(&storefront);
        fs::write(storefront.join("nuxt.config.ts"), "export default {}\n").unwrap();
        fs::create_dir_all(storefront.join("app/services")).unwrap();
        fs::write(
            storefront.join("app/services/api.ts"),
            r#"export const api = {
  login: () => getClient().fetch('/shop/loginShop', { method: 'POST' }),
  me: () => getClient().fetch('/shop/me', { method: 'POST' }),
  list: () => getClient().fetch('/shop/listOrders', { method: 'POST' }),
  rates: () => getClient().fetch('/site/getPriceList', { method: 'POST' }),
  refresh: () => getClient().fetch('/refresh_session', { method: 'POST' }),
};
"#,
        )
        .unwrap();
        commit_all(&storefront);

        let repos = scan_directory(&tmp).unwrap();
        let mut cfg = build_workspace_config(&repos, &tmp, false);
        assert!(discover_workspace_clients(&mut cfg, &tmp).is_empty());

        assert_eq!(cfg.clients.len(), 1);
        assert_eq!(cfg.clients[0].callee, "getClient().fetch");
        assert_eq!(
            cfg.clients[0].target_service, "orders-api",
            "must match committed HEAD routes (5 hits) instead of losing to billing-api (3 hits) due to uncommitted worktree rename"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(prefix: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            use std::time::{SystemTime, UNIX_EPOCH};

            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "laine-{prefix}-{}-{nanos}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn no_framework_routes(
        _git: &GitRepo,
        _service: &ServiceConfig,
        _revision: &str,
        _routes: &RouteSourceConfig,
    ) -> Vec<String> {
        Vec::new()
    }

    fn commit_git_repo(dir: &Path) {
        let commands: [&[&str]; 4] = [
            &["config", "user.name", "Laine Test"],
            &["config", "user.email", "test@laine.local"],
            &["add", "."],
            &["commit", "-m", "init"],
        ];
        for args in commands {
            let status = Command::new("git")
                .current_dir(dir)
                .args(args)
                .status()
                .expect("git should run");
            assert!(status.success());
        }
    }

    #[test]
    fn explicit_config_and_workspace_never_fall_back_to_ephemeral() {
        let tmp = TempTestDir::new("zc-explicit");
        let repo = tmp.path().join("orders-api");
        init_git_repo(&repo);
        fs::write(repo.join("openapi.yaml"), "openapi: 3.0.3\npaths: {}\n").unwrap();

        let registry_path = tmp.path().join("workspaces.toml");
        let missing_cfg = tmp.path().join("missing.toml");

        let err = resolve_workspace_from_cwd(
            &repo,
            Some(&missing_cfg),
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err();
        assert!(matches!(err, LaineError::Io { .. }), "got: {err:?}");

        let err = resolve_target_from_cwd(
            &repo,
            Some(&missing_cfg),
            None,
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err();
        assert!(matches!(err, LaineError::Io { .. }), "got: {err:?}");

        let broken_cfg = tmp.path().join("broken.toml");
        fs::write(&broken_cfg, "version = [").unwrap();
        let err = resolve_target_from_cwd(
            &repo,
            Some(&broken_cfg),
            None,
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err();
        assert!(matches!(err, LaineError::ConfigParse(_)), "got: {err:?}");

        let err = resolve_workspace_from_cwd(
            &repo,
            None,
            Some("nonexistent-ws"),
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err();
        assert!(matches!(err, LaineError::ConfigInvalid(_)), "got: {err:?}");

        let err = resolve_target_from_cwd(
            &repo,
            None,
            Some("nonexistent-ws"),
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err();
        assert!(matches!(err, LaineError::ConfigInvalid(_)), "got: {err:?}");
    }

    #[test]
    fn ancestor_laine_toml_beats_registry_and_blocks_ephemeral_fallback() {
        let tmp = TempTestDir::new("zc-precedence");
        let ws_root = tmp.path().join("monorepo");
        let api = ws_root.join("api");
        let unlisted = ws_root.join("unlisted-repo");
        init_git_repo(&api);
        init_git_repo(&unlisted);

        let local_cfg_path = ws_root.join("laine.toml");
        WorkspaceConfig {
            version: 1,
            services: vec![ServiceConfig {
                subdir: None,
                include: Vec::new(),
                name: "api".into(),
                path: api.clone(),
                openapi: None,
                routes: None,
                base_urls: Vec::new(),
            }],
            clients: Vec::new(),
            env: BTreeMap::new(),
            policy: PolicyConfig {
                fail_on: Severity::Critical,
                ignore_endpoints: Vec::new(),
                fail_on_unresolved: false,
            },
            cache_path: None,
        }
        .save_to_path(&local_cfg_path)
        .unwrap();

        let reg_cfg_path = tmp.path().join("registered.toml");
        WorkspaceConfig {
            version: 1,
            services: vec![ServiceConfig {
                subdir: None,
                include: Vec::new(),
                name: "api".into(),
                path: api.clone(),
                openapi: None,
                routes: None,
                base_urls: Vec::new(),
            }],
            clients: Vec::new(),
            env: BTreeMap::new(),
            policy: PolicyConfig::default(),
            cache_path: None,
        }
        .save_to_path(&reg_cfg_path)
        .unwrap();

        let registry_path = tmp.path().join("workspaces.toml");
        let mut reg = WorkspaceRegistry::empty();
        reg.register("shop", reg_cfg_path, false).unwrap();
        reg.save_to_path(&registry_path).unwrap();

        // Ancestor laine.toml wins over workspaces.toml and ephemeral.
        let target =
            resolve_target_from_cwd(&api, None, None, None, &registry_path, no_framework_routes)
                .unwrap();
        assert!(!target.workspace.source.is_ephemeral());
        assert_eq!(target.workspace.source.workspace_name(), None);
        assert_eq!(target.workspace.source.ephemeral_kind(), None);
        assert_eq!(
            target.workspace.source.identity_path(),
            normalize_absolute_path(&local_cfg_path)
        );
        assert_eq!(target.workspace.config.policy.fail_on, Severity::Critical);
        assert_eq!(target.repo_name, "api");

        // Workspace root with laine.toml resolves directly for workspace-level commands.
        let ws =
            resolve_workspace_from_cwd(&ws_root, None, None, &registry_path, no_framework_routes)
                .unwrap();
        assert_eq!(
            ws.source.identity_path(),
            normalize_absolute_path(&local_cfg_path)
        );

        // Anti-shadowing barrier: unlisted Git repo under ancestor laine.toml must NOT fall back.
        let err = resolve_target_from_cwd(
            &unlisted,
            None,
            None,
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err();
        assert!(matches!(err, LaineError::ConfigInvalid(_)), "got: {err:?}");

        let err =
            resolve_workspace_from_cwd(&unlisted, None, None, &registry_path, no_framework_routes)
                .unwrap_err();
        assert!(matches!(err, LaineError::ConfigInvalid(_)), "got: {err:?}");

        // Broken ancestor laine.toml surfaces ConfigParse and NEVER falls back to ephemeral.
        let broken_root = tmp.path().join("broken-parent");
        let child_repo = broken_root.join("child-api");
        init_git_repo(&child_repo);
        fs::write(broken_root.join("laine.toml"), "version = [broken").unwrap();

        let err = resolve_target_from_cwd(
            &child_repo,
            None,
            None,
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err();
        assert!(matches!(err, LaineError::ConfigParse(_)), "got: {err:?}");

        let err = resolve_workspace_from_cwd(
            &child_repo,
            None,
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err();
        assert!(matches!(err, LaineError::ConfigParse(_)), "got: {err:?}");
    }

    #[test]
    fn registry_wins_over_ephemeral_and_ambiguity_does_not_fall_back() {
        let tmp = TempTestDir::new("zc-registry");
        let repo_one = tmp.path().join("solo-api");
        let repo_ambig = tmp.path().join("shared-api");
        init_git_repo(&repo_one);
        init_git_repo(&repo_ambig);

        let cfg_solo = tmp.path().join("solo.toml");
        WorkspaceConfig {
            version: 1,
            services: vec![ServiceConfig {
                subdir: None,
                include: Vec::new(),
                name: "custom-solo-name".into(),
                path: repo_one.clone(),
                openapi: None,
                routes: None,
                base_urls: Vec::new(),
            }],
            clients: Vec::new(),
            env: BTreeMap::new(),
            policy: PolicyConfig::default(),
            cache_path: None,
        }
        .save_to_path(&cfg_solo)
        .unwrap();

        let cfg_a = tmp.path().join("ws-a.toml");
        let cfg_b = tmp.path().join("ws-b.toml");
        for cfg in [&cfg_a, &cfg_b] {
            WorkspaceConfig {
                version: 1,
                services: vec![ServiceConfig {
                    subdir: None,
                    include: Vec::new(),
                    name: "shared-api".into(),
                    path: repo_ambig.clone(),
                    openapi: None,
                    routes: None,
                    base_urls: Vec::new(),
                }],
                clients: Vec::new(),
                env: BTreeMap::new(),
                policy: PolicyConfig::default(),
                cache_path: None,
            }
            .save_to_path(cfg)
            .unwrap();
        }

        let registry_path = tmp.path().join("workspaces.toml");
        let mut reg = WorkspaceRegistry::empty();
        reg.register("solo", cfg_solo, false).unwrap();
        reg.register("ws-a", cfg_a, false).unwrap();
        reg.register("ws-b", cfg_b, false).unwrap();
        reg.save_to_path(&registry_path).unwrap();

        let target = resolve_target_from_cwd(
            &repo_one,
            None,
            None,
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap();
        assert!(!target.workspace.source.is_ephemeral());
        assert_eq!(target.workspace.source.workspace_name(), Some("solo"));
        assert_eq!(target.repo_name, "custom-solo-name");

        let err = resolve_target_from_cwd(
            &repo_ambig,
            None,
            None,
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ws-a") && err.contains("ws-b"), "got: {err}");

        let err = resolve_workspace_from_cwd(
            &repo_ambig,
            None,
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ws-a") && err.contains("ws-b"), "got: {err}");
    }

    #[test]
    fn ephemeral_single_repo_resolves_consistently_from_root_and_nested_dir_without_writing_files()
    {
        let tmp = TempTestDir::new("zc-single");
        let repo = tmp.path().join("billing-api");
        init_git_repo(&repo);
        fs::write(repo.join("openapi.yaml"), "openapi: 3.0.3\npaths: {}\n").unwrap();
        let nested = repo.join("src").join("routes");
        fs::create_dir_all(&nested).unwrap();

        let entries_before: BTreeSet<String> = fs::read_dir(&repo)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();

        let registry_path = tmp.path().join("missing-workspaces.toml");
        let from_root =
            resolve_target_from_cwd(&repo, None, None, None, &registry_path, no_framework_routes)
                .unwrap();
        let from_nested = resolve_target_from_cwd(
            &nested,
            None,
            None,
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap();

        assert!(from_root.workspace.source.is_ephemeral());
        assert_eq!(
            from_root.workspace.source.ephemeral_kind(),
            Some(EphemeralWorkspaceKind::SingleRepo)
        );
        assert!(
            from_root
                .workspace
                .source
                .display_label()
                .starts_with("ephemeral (single-repo): ")
        );
        assert_eq!(from_root.repo_name, "billing-api");
        assert_eq!(from_nested.repo_name, "billing-api");
        assert_eq!(
            from_root.workspace.source.identity_path(),
            from_nested.workspace.source.identity_path()
        );
        assert_eq!(
            from_root.workspace.config_dir,
            normalize_absolute_path(&repo)
        );
        assert_eq!(from_root.workspace.config.policy.fail_on, Severity::High);
        assert_eq!(from_root.workspace.config.cache_path, None);

        // Explicit mismatched --repo must fail rather than silently ignoring the flag.
        let err = resolve_target_from_cwd(
            &nested,
            None,
            None,
            Some("wrong-repo"),
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("wrong-repo") && err.contains("billing-api"),
            "got: {err}"
        );

        // Explicit matching --repo succeeds.
        let matched = resolve_target_from_cwd(
            &nested,
            None,
            None,
            Some("billing-api"),
            &registry_path,
            no_framework_routes,
        )
        .unwrap();
        assert_eq!(matched.repo_name, "billing-api");

        // Zero files written inside the repository or registry.
        let entries_after: BTreeSet<String> = fs::read_dir(&repo)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries_before, entries_after);
        assert!(!registry_path.exists());
    }

    #[test]
    fn ephemeral_multi_repo_auto_selects_unique_producer_and_infers_clients() {
        let tmp = TempTestDir::new("zc-multi-single-prod");
        let parent = tmp.path().join("workspace-folder");
        fs::create_dir_all(&parent).unwrap();

        let api = parent.join("orders-api");
        init_git_repo(&api);
        fs::write(
            api.join("package.json"),
            r#"{"dependencies": {"express": "^4.19.0"}}"#,
        )
        .unwrap();
        commit_git_repo(&api);

        let web = parent.join("orders-web");
        init_git_repo(&web);
        fs::write(web.join("package.json"), r#"{"name": "orders-web"}"#).unwrap();
        fs::create_dir_all(web.join("src")).unwrap();
        fs::write(
            web.join("src/api.ts"),
            "export const listOrders = () => apiClient.get('/orders');\n",
        )
        .unwrap();
        commit_git_repo(&web);

        let registry_path = tmp.path().join("workspaces.toml");
        let target = resolve_target_from_cwd(
            &parent,
            None,
            None,
            None,
            &registry_path,
            |_git, service, _rev, _routes| {
                if service.name == "orders-api" {
                    vec!["/orders".to_string()]
                } else {
                    Vec::new()
                }
            },
        )
        .unwrap();

        assert!(target.workspace.source.is_ephemeral());
        assert_eq!(
            target.workspace.source.ephemeral_kind(),
            Some(EphemeralWorkspaceKind::MultiRepo)
        );
        assert!(
            target
                .workspace
                .source
                .display_label()
                .starts_with("ephemeral (multi-repo): ")
        );
        assert_eq!(target.repo_name, "orders-api");
        assert_eq!(target.workspace.config.services.len(), 2);
        assert_eq!(target.workspace.config.clients.len(), 1);
        assert_eq!(target.workspace.config.clients[0].callee, "apiClient");
        assert_eq!(
            target.workspace.config.clients[0]
                .consumer_service
                .as_deref(),
            Some("orders-web")
        );
        assert_eq!(
            target.workspace.config.clients[0].target_service,
            "orders-api"
        );
    }

    #[test]
    fn ephemeral_multi_repo_requires_disambiguation_when_multiple_producers_exist() {
        let tmp = TempTestDir::new("zc-multi-ambig");
        let parent = tmp.path().join("projects");
        fs::create_dir_all(&parent).unwrap();

        for name in ["api-a", "api-b"] {
            let repo = parent.join(name);
            init_git_repo(&repo);
            fs::write(repo.join("openapi.yaml"), "openapi: 3.0.3\npaths: {}\n").unwrap();
        }

        let registry_path = tmp.path().join("workspaces.toml");
        let err = resolve_target_from_cwd(
            &parent,
            None,
            None,
            None,
            &registry_path,
            no_framework_routes,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("api-a") && err.contains("api-b") && err.contains("--repo"),
            "got: {err}"
        );

        let selected = resolve_target_from_cwd(
            &parent,
            None,
            None,
            Some("api-a"),
            &registry_path,
            no_framework_routes,
        )
        .unwrap();
        assert_eq!(selected.repo_name, "api-a");
        assert_eq!(
            selected.workspace.source.ephemeral_kind(),
            Some(EphemeralWorkspaceKind::MultiRepo)
        );
    }

    #[test]
    fn ephemeral_scan_guardrails_reject_unsafe_roots_and_enforce_caps_and_ignore_symlinks() {
        // 1. Unsafe scan roots are rejected, while subdirectories of HOME and temp_dir are allowed.
        let fs_root = if cfg!(windows) {
            PathBuf::from(r"C:\")
        } else {
            PathBuf::from("/")
        };
        assert!(is_unsafe_ephemeral_scan_root(&fs_root).is_some());
        assert!(is_unsafe_ephemeral_scan_root(&std::env::temp_dir()).is_some());

        if let Ok(home) = env::var("USERPROFILE").or_else(|_| env::var("HOME"))
            && !home.trim().is_empty()
        {
            let home_path = PathBuf::from(home);
            assert!(is_unsafe_ephemeral_scan_root(&home_path).is_some());
            assert!(is_unsafe_ephemeral_scan_root(&home_path.join("laine-subproject")).is_none());
        }

        let tmp = TempTestDir::new("zc-guardrails");
        assert!(is_unsafe_ephemeral_scan_root(tmp.path()).is_none());

        // `scan_directory_ephemeral` refuses unsafe roots before reading entries.
        let err = scan_directory_ephemeral(&std::env::temp_dir(), EphemeralScanLimits::default())
            .unwrap_err();
        assert!(matches!(err, LaineError::ConfigInvalid(_)));

        // 2. Hard cap on max_entries.
        let many_entries = tmp.path().join("many-entries");
        fs::create_dir_all(&many_entries).unwrap();
        for idx in 0..4 {
            fs::create_dir_all(many_entries.join(format!("dir-{idx}"))).unwrap();
        }
        let err = scan_directory_ephemeral(
            &many_entries,
            EphemeralScanLimits {
                max_entries: 3,
                max_repos: 32,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("more than 3 entries"), "got: {err}");

        // 3. Hard cap on max_repos.
        let many_repos = tmp.path().join("many-repos");
        fs::create_dir_all(&many_repos).unwrap();
        for idx in 0..3 {
            init_git_repo(&many_repos.join(format!("repo-{idx}")));
        }
        let err = scan_directory_ephemeral(
            &many_repos,
            EphemeralScanLimits {
                max_entries: 256,
                max_repos: 2,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("more than 2 Git repositories"), "got: {err}");

        // 4. Ignored noisy directories and symlinks/junctions are skipped.
        let filtered = tmp.path().join("filtered");
        fs::create_dir_all(&filtered).unwrap();
        init_git_repo(&filtered.join("real-api"));
        for ignored in [
            ".hidden",
            "node_modules",
            "target",
            "vendor",
            "dist",
            "build",
        ] {
            init_git_repo(&filtered.join(ignored));
        }

        let external_repo = tmp.path().join("external-linked-repo");
        init_git_repo(&external_repo);
        let link_path = filtered.join("linked-api");
        let link_created = create_dir_link(&external_repo, &link_path);

        let repos = scan_directory_ephemeral(&filtered, EphemeralScanLimits::default()).unwrap();
        let names: Vec<&str> = repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["real-api"]);
        if link_created {
            assert!(
                !names.contains(&"linked-api"),
                "directory symlink/junction must not be followed"
            );
        }

        // 5. Empty or non-Git directory returns ConfigInvalid.
        let empty = tmp.path().join("empty-dir");
        fs::create_dir_all(empty.join("plain-folder")).unwrap();
        let registry_path = tmp.path().join("workspaces.toml");
        let err =
            resolve_workspace_from_cwd(&empty, None, None, &registry_path, no_framework_routes)
                .unwrap_err();
        assert!(matches!(err, LaineError::ConfigInvalid(_)), "got: {err:?}");
    }

    fn create_dir_link(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(target, link).is_ok() {
                return true;
            }
            Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &link.to_string_lossy(),
                    &target.to_string_lossy(),
                ])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        }
    }

    #[test]
    fn ephemeral_workspace_kind_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&EphemeralWorkspaceKind::SingleRepo).unwrap(),
            "\"single_repo\""
        );
        assert_eq!(
            serde_json::to_string(&EphemeralWorkspaceKind::MultiRepo).unwrap(),
            "\"multi_repo\""
        );
    }
}
