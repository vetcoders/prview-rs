//! prview MCP server (`prview mcp`).
//!
//! A thin contract adapter that lets agents run reviews and consume the
//! verdict/artifacts through MCP tools instead of the CLI. Transport is stdio;
//! tools are stateless and idempotent — every call carries an explicit `repo`
//! path and reads truth from storage (`~/.prview/`), never from process cwd or
//! in-memory session state. See `2026-07-01-prview-mcp-v1-design.md`.

pub mod read;
pub mod run;
pub mod types;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router, transport::stdio};
use serde::{Deserialize, Serialize};
use serde_json::json;
use types::error_class;

// ---------------------------------------------------------------------------
// Tool argument schemas
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct HealthArgs {
    /// Absolute path to a git repository. When provided, repo-specific tool
    /// availability (profile) is included; omit for a global-only probe.
    #[serde(default)]
    pub repo: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StateArgs {
    /// Absolute path to the git repository to inspect.
    pub repo: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RunReviewArgs {
    /// Explicitly allow project tools, build scripts, plugins and tests. Not a sandbox.
    #[serde(default)]
    pub allow_project_execution: bool,
    /// Absolute path to the git repository to review.
    pub repo: String,
    /// Base ref to diff against. Default: merge-base with the repo default branch.
    #[serde(default)]
    pub base: Option<String>,
    /// "quick" (synchronous, 120s budget) or "deep" (async; poll verdict). Default quick.
    #[serde(default)]
    pub profile: Option<String>,
    /// Run every test instead of the ones related to the change (`--full-tests`).
    /// Default false: an MCP review narrows its test suites like any local run.
    #[serde(default)]
    pub full_tests: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VerdictArgs {
    /// Absolute path to the git repository.
    pub repo: String,
    /// Opaque run id. Default: latest run for the current repo HEAD.
    #[serde(default)]
    pub run_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FindingsArgs {
    /// Absolute path to the git repository.
    pub repo: String,
    /// Opaque run id. Default: latest run for the current repo HEAD.
    #[serde(default)]
    pub run_id: Option<String>,
    /// Filter to a single SARIF level (e.g. "error", "warning", "note").
    #[serde(default)]
    pub severity: Option<String>,
    /// Filter to findings whose file path starts with this prefix.
    #[serde(default)]
    pub path: Option<String>,
    /// Opaque pagination cursor from a previous call's `next_cursor`.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Max items to return in this page.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadArtifactArgs {
    /// Absolute path to the git repository.
    pub repo: String,
    /// Opaque run id owning the artifact.
    pub run_id: String,
    /// Pack-relative artifact path (e.g. "00_summary/MERGE_GATE.json").
    pub artifact: String,
    /// Opaque pagination cursor from a previous call's `next_cursor`.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Max lines to return in this page.
    #[serde(default)]
    pub limit: Option<usize>,
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct PrviewMcp {
    tool_router: rmcp::handler::server::router::tool::ToolRouter<Self>,
}

impl Default for PrviewMcp {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_router]
impl PrviewMcp {
    pub fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        name = "health",
        description = "Call once at session start to confirm prview is operational."
    )]
    async fn health(&self, Parameters(args): Parameters<HealthArgs>) -> CallToolResult {
        let git_ok = crate::git::git_cmd()
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

        // deps_repo is only meaningful with a repo (the profile picks the tools).
        let deps_repo = match args.repo.as_deref() {
            Some(repo) => match read::resolve_repo_root(repo) {
                Ok(root) => match crate::config::Config::for_state_viewer(&root) {
                    Ok(config) => {
                        let kind = config.profile.kind;
                        json!({
                            "profile": kind.as_str(),
                            "tools": profile_tool_availability(kind),
                        })
                    }
                    // Repo exists but profile detection failed: honest null, not a fabricated profile.
                    Err(_) => serde_json::Value::Null,
                },
                Err(_) => serde_json::Value::Null,
            },
            None => serde_json::Value::Null,
        };

        types::tool_success(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "protocol": types::SCHEMA_VERSION,
            "deps_global": { "git": git_ok },
            "deps_repo": deps_repo,
        }))
    }

    #[tool(
        name = "state",
        description = "Cheap repo snapshot: branch, HEAD, dirty, latest run. Use before deciding whether a fresh run_review is needed."
    )]
    async fn state(&self, Parameters(args): Parameters<StateArgs>) -> CallToolResult {
        let root = match read::resolve_repo_root(&args.repo) {
            Ok(root) => root,
            Err(e) => return e.into_result(),
        };

        let repo_state = match crate::state::collect_state(
            &root,
            &crate::state::StateOpts {
                fast: true,
                json: true,
                hot: false,
            },
        ) {
            Ok(s) => s,
            Err(e) => {
                return types::tool_error(
                    types::state_read_error_class(&e),
                    &format!("failed to read repo state: {e}"),
                    json!({}),
                );
            }
        };

        let repo_name = crate::config::repo_name_from_root(&root);
        // Same storage key as the write path so detached-HEAD runs resolve.
        let branch_key = crate::config::storage_branch_key(&root);
        let index = crate::storage::RunIndex::load();

        let running_for_head = running_run_summary(&repo_name, &branch_key, Some(&repo_state.head));
        let running_any = running_run_summary(&repo_name, &branch_key, None);

        let for_head = running_for_head
            .or_else(|| {
                read::latest_for_head(&index, &repo_name, &branch_key, &repo_state.head)
                    .map(run_summary_for_state)
            })
            .unwrap_or(serde_json::Value::Null);
        let any = running_any
            .or_else(|| {
                read::latest_any(&index, &repo_name, &branch_key).map(run_summary_for_state)
            })
            .unwrap_or(serde_json::Value::Null);

        let dirty = repo_state.is_dirty();
        let base_selection = run::select_bases(&root, None);

        types::tool_success(json!({
            "branch": repo_state.branch,
            "commit": repo_state.head,
            "default_branch": base_selection.bases.first().cloned(),
            "base_fallback": base_selection.base_fallback,
            "base_caveats": base_selection.caveats,
            "dirty": dirty,
            "files_changed": repo_state.files_changed,
            "latest_run_for_head": for_head,
            "latest_run_any": any,
        }))
    }

    #[tool(
        name = "run_review",
        description = "Generate a review pack. Project commands are NOT_RUN unless allow_project_execution=true explicitly acknowledges host code execution (not a sandbox). profile=quick is synchronous (120s budget). profile=deep returns immediately with run_id; poll verdict(run_id) for completion. Authorized test suites are narrowed to the change; pass full_tests=true to run everything."
    )]
    async fn run_review(&self, Parameters(args): Parameters<RunReviewArgs>) -> CallToolResult {
        let root = match read::resolve_repo_root(&args.repo) {
            Ok(root) => root,
            Err(e) => return e.into_result(),
        };
        let profile = match run::Profile::parse(args.profile.as_deref()) {
            Ok(p) => p,
            Err(e) => return e.into_result(),
        };
        match run::start(
            &root,
            args.base,
            profile,
            args.full_tests,
            args.allow_project_execution,
        )
        .await
        {
            Ok(body) => types::tool_success(body),
            Err(e) => e.into_result(),
        }
    }

    #[tool(
        name = "verdict",
        description = "Single decision truth for a run. Default: latest run for repo HEAD. For deep runs poll this until status=completed."
    )]
    async fn verdict(&self, Parameters(args): Parameters<VerdictArgs>) -> CallToolResult {
        let root = match read::resolve_repo_root(&args.repo) {
            Ok(root) => root,
            Err(e) => return e.into_result(),
        };
        let resolved = match read::resolve_run(&root, args.run_id.as_deref()) {
            Ok(r) => r,
            Err(e) => return e.into_result(),
        };

        match read::run_status(&resolved.run_dir) {
            read::RunStatus::Completed => {
                let decision = match read::read_decision(&resolved.run_dir) {
                    Ok(d) => d,
                    Err(e) => return e.into_result(),
                };
                types::tool_success(json!({
                    "run_id": resolved.run_id,
                    "commit": resolved.commit,
                    "status": "completed",
                    "base_used": decision.base_used,
                    "merge_recommendation": decision.merge_recommendation,
                    "allow_merge": decision.allow_merge,
                    "verdict": decision.verdict,
                    "enforcement_disposition": decision.enforcement_disposition,
                    "blocking_issues": decision.blocking_issues,
                    "caveats": decision.caveats,
                    "gates": read::read_gates(&resolved.run_dir),
                    "generated_at": read::read_generated_at(&resolved.run_dir),
                }))
            }
            read::RunStatus::Running { .. } => types::tool_success(
                read::read_running_marker(&resolved.run_dir)
                    .map(|marker| in_progress_body(&resolved.run_id, &resolved.commit, &marker))
                    .unwrap_or_else(|| {
                        json!({
                            "run_id": resolved.run_id,
                            "commit": resolved.commit,
                            "status": "in_progress",
                            "run_status": "running",
                            "started_at": serde_json::Value::Null,
                            "elapsed_s": serde_json::Value::Null,
                            "base_used": [],
                            "retry_after_ms": 5000,
                        })
                    }),
            ),
            read::RunStatus::Stale { started_at, .. } => {
                let marker = read::read_running_marker(&resolved.run_dir);
                types::tool_success(json!({
                    "run_id": resolved.run_id,
                    "commit": resolved.commit,
                    "status": "stale",
                    "started_at": started_at,
                    "base_used": marker.map(|m| m.base_used).unwrap_or_default(),
                }))
            }
            read::RunStatus::Failed => types::tool_success(json!({
                "run_id": resolved.run_id,
                "commit": resolved.commit,
                "status": "failed",
                "base_used": [],
            })),
        }
    }

    #[tool(
        name = "findings",
        description = "Paged structured findings for a run. Prefer this over read_artifact."
    )]
    async fn findings(&self, Parameters(args): Parameters<FindingsArgs>) -> CallToolResult {
        let root = match read::resolve_repo_root(&args.repo) {
            Ok(root) => root,
            Err(e) => return e.into_result(),
        };
        let resolved = match read::resolve_run(&root, args.run_id.as_deref()) {
            Ok(r) => r,
            Err(e) => return e.into_result(),
        };
        if let Err(e) = require_completed(&resolved.run_dir) {
            return e.into_result();
        }

        let mut items = read::read_findings(&resolved.run_dir);
        if let Some(sev) = &args.severity {
            items.retain(|i| i.severity.eq_ignore_ascii_case(sev));
        }
        if let Some(prefix) = &args.path {
            items.retain(|i| i.file.starts_with(prefix));
        }

        let total = items.len();
        let offset = parse_cursor(&args.cursor).min(total);
        let limit = args.limit.unwrap_or(100).clamp(1, 1000);
        let page: Vec<serde_json::Value> = items
            .iter()
            .skip(offset)
            .take(limit)
            .map(|i| {
                json!({
                    "file": i.file,
                    "line": i.line,
                    "severity": i.severity,
                    "rule": i.rule,
                    "message": i.message,
                    "artifact_ref": read::sarif_ref(),
                })
            })
            .collect();
        let next = offset + page.len();
        let next_cursor = if next < total {
            Some(next.to_string())
        } else {
            None
        };

        types::tool_success(json!({
            "items": page,
            "total": total,
            "next_cursor": next_cursor,
        }))
    }

    #[tool(
        name = "read_artifact",
        description = "Raw artifact body, paged. Use only when findings/verdict summaries are not enough."
    )]
    async fn read_artifact(
        &self,
        Parameters(args): Parameters<ReadArtifactArgs>,
    ) -> CallToolResult {
        let root = match read::resolve_repo_root(&args.repo) {
            Ok(root) => root,
            Err(e) => return e.into_result(),
        };
        let resolved = match read::resolve_run(&root, Some(&args.run_id)) {
            Ok(r) => r,
            Err(e) => return e.into_result(),
        };

        // Logs are always readable (a failed/stale run must expose its post-mortem);
        // every other artifact requires a completed pack.
        let is_log = args.artifact == "run.log" || args.artifact == "run.stderr.log";
        if !is_log
            && read::run_status(&resolved.run_dir) != read::RunStatus::Completed
            && let Err(e) = require_completed(&resolved.run_dir)
        {
            return e.into_result();
        }

        let path = match read::resolve_artifact_path(&resolved.run_dir, &args.artifact) {
            Ok(p) => p,
            Err(e) => return e.into_result(),
        };
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => {
                return types::tool_error(
                    error_class::ARTIFACT_MISSING,
                    "artifact is not readable as UTF-8 text",
                    json!({ "artifact": args.artifact }),
                );
            }
        };

        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();
        let offset = parse_cursor(&args.cursor).min(total_lines);
        let limit = args.limit.unwrap_or(200).clamp(1, 5000);
        let taken: Vec<&str> = lines.iter().skip(offset).take(limit).copied().collect();
        let next = offset + taken.len();
        let next_cursor = if next < total_lines {
            Some(next.to_string())
        } else {
            None
        };

        types::tool_success(json!({
            "content": taken.join("\n"),
            "total_lines": total_lines,
            "next_cursor": next_cursor,
        }))
    }
}

/// Parse an opaque pagination cursor (numeric offset). An absent or malformed
/// cursor starts from the beginning.
fn parse_cursor(cursor: &Option<String>) -> usize {
    cursor
        .as_deref()
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(0)
}

/// Require a completed run for full artifact/finding reads. Maps non-completed
/// status to the fail-loud error class (with a retry hint while running).
fn require_completed(run_dir: &std::path::Path) -> Result<(), types::ToolError> {
    match read::run_status(run_dir) {
        read::RunStatus::Completed => Ok(()),
        read::RunStatus::Running { .. } => Err(types::ToolError::with_extra(
            error_class::STALE_RUN,
            "run is still in progress; poll verdict(run_id) until status=completed",
            json!({ "retry_after_ms": 5000 }),
        )),
        read::RunStatus::Stale { .. } => Err(types::ToolError::new(
            error_class::STALE_RUN,
            "run is stale (its process died before completing)",
        )),
        read::RunStatus::Failed => Err(types::ToolError::new(
            error_class::RUN_FAILED,
            "run failed and produced no completed pack",
        )),
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for PrviewMcp {
    fn get_info(&self) -> rmcp::model::ServerConfig {
        use rmcp::model::{Implementation, InitializeResult, ServerCapabilities};
        // Report a prview identity rather than the SDK default (which infers
        // "rmcp" from the SDK crate's build env).
        let mut server_info = Implementation::from_build_env();
        server_info.name = "prview".to_string();
        server_info.version = env!("CARGO_PKG_VERSION").to_string();

        let mut info = InitializeResult::new(ServerCapabilities::builder().enable_tools().build());
        info.server_info = server_info;
        info.instructions = Some(
            "prview review server. Call health at session start, run_review to generate a \
             review pack, then verdict/findings/read_artifact to consume it. Every tool takes \
             an absolute `repo` path; responses carry schema_version prview.mcp.v1."
                .to_string(),
        );
        info
    }
}

/// Probe availability of the profile-relevant external tools (cheap `which`).
fn profile_tool_availability(kind: crate::config::ProfileKind) -> serde_json::Value {
    use crate::config::ProfileKind;
    const RUST: &[&str] = &["cargo", "cargo-clippy", "rustfmt"];
    const JS: &[&str] = &["node", "npm"];
    const PYTHON: &[&str] = &["python3", "ruff", "mypy"];

    let mut tools: Vec<&str> = Vec::new();
    match kind {
        ProfileKind::Rust => tools.extend_from_slice(RUST),
        ProfileKind::Js => tools.extend_from_slice(JS),
        ProfileKind::Python => tools.extend_from_slice(PYTHON),
        ProfileKind::Mixed => {
            tools.extend_from_slice(RUST);
            tools.extend_from_slice(JS);
            tools.extend_from_slice(PYTHON);
        }
        ProfileKind::Generic => {}
    }

    let map: serde_json::Map<String, serde_json::Value> = tools
        .into_iter()
        .map(|bin| (bin.to_string(), json!(which::which(bin).is_ok())))
        .collect();
    serde_json::Value::Object(map)
}

fn elapsed_s(started_at: &str) -> Option<i64> {
    let started = chrono::DateTime::parse_from_rfc3339(started_at).ok()?;
    let elapsed = chrono::Local::now()
        .fixed_offset()
        .signed_duration_since(started);
    Some(elapsed.num_seconds().max(0))
}

fn in_progress_body(run_id: &str, commit: &str, marker: &read::RunningMarker) -> serde_json::Value {
    json!({
        "run_id": run_id,
        "commit": commit,
        "status": "in_progress",
        "run_status": "running",
        "started_at": marker.started_at.clone(),
        "elapsed_s": elapsed_s(&marker.started_at),
        "profile": marker.profile.clone(),
        "base_used": marker.base_used.clone(),
        "retry_after_ms": 5000,
    })
}

fn running_run_summary(
    repo_name: &str,
    branch_key: &str,
    head: Option<&str>,
) -> Option<serde_json::Value> {
    let base = crate::config::prview_home()
        .join("runs")
        .join(repo_name)
        .join(branch_key);
    running_run_summary_from_base(&base, head)
}

fn running_run_summary_from_base(
    base: &std::path::Path,
    head: Option<&str>,
) -> Option<serde_json::Value> {
    running_run_summary_from_base_with(base, head, read::run_status, read::read_running_marker)
}

fn running_run_summary_from_base_with(
    base: &std::path::Path,
    head: Option<&str>,
    run_status: impl Fn(&std::path::Path) -> read::RunStatus,
    read_marker: impl Fn(&std::path::Path) -> Option<read::RunningMarker>,
) -> Option<serde_json::Value> {
    let mut candidates: Vec<(String, serde_json::Value)> = Vec::new();
    for entry in std::fs::read_dir(base).ok()?.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // Do not follow the completed-run `latest` alias as a second run id.
        if !file_type.is_dir() {
            continue;
        }
        let run_dir = entry.path();
        let Some(run_id) = run_dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(marker) = read_marker(&run_dir) else {
            continue;
        };
        if let Some(head) = head
            && !read::commit_matches(&marker.commit, head)
        {
            continue;
        }
        // Only marker-bearing candidates can be Running. Filter markerless
        // history and off-HEAD markers before probing durable publication.
        if !matches!(run_status(&run_dir), read::RunStatus::Running { .. }) {
            continue;
        }
        let body = in_progress_body(run_id, &marker.commit, &marker);
        candidates.push((marker.started_at.clone(), body));
    }
    candidates
        .into_iter()
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, body)| body)
}

/// Summarize a registered (completed) run for the `state` snapshot.
///
/// `profile` (quick/deep) is not persisted in the v1 index, so it is reported
/// as `null` rather than fabricated; `base_used` is read from the run's
/// MERGE_GATE (one small file). Registered index entries are, by construction,
/// completed runs.
fn run_summary_for_state(entry: &crate::storage::RunEntry) -> serde_json::Value {
    json!({
        "run_id": entry.id,
        "commit": entry.commit,
        "status": "completed",
        "profile": serde_json::Value::Null,
        "base_used": read::read_bases(&entry.path),
        "merge_status": entry.merge_status,
        "generated_at": entry.created_at,
    })
}

/// Serve the MCP protocol over stdio until the client disconnects.
pub async fn serve() -> anyhow::Result<()> {
    let service = PrviewMcp::new().serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[derive(Debug, Serialize)]
struct ProbeReport {
    ok: bool,
    version: String,
    schema_version: String,
    tools: usize,
    response_ms: u128,
}

#[derive(Debug, Serialize)]
struct ProbeFailureBody {
    ok: bool,
    step: String,
    error: String,
    timeout_s: u64,
}

#[derive(Debug)]
struct ProbeFailure {
    step: &'static str,
    message: String,
}

impl ProbeFailure {
    fn new(step: &'static str, message: impl Into<String>) -> Self {
        Self {
            step,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.step, self.message)
    }
}

impl std::error::Error for ProbeFailure {}

struct ProbeSession {
    child: tokio::process::Child,
    reader: tokio::io::BufReader<tokio::process::ChildStdout>,
    next_id: i64,
}

// A bare "mcp" is a libtest filter. The explicit server-mode option is
// accepted by prview but rejected by libtest before any child tests run.
fn mcp_probe_command(executable: &std::path::Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(executable);
    command.args(["mcp", "--stdio"]);
    command
}

impl ProbeSession {
    async fn start() -> Result<Self, ProbeFailure> {
        let exe = std::env::current_exe().map_err(|e| ProbeFailure::new("spawn", e.to_string()))?;
        let mut cmd = mcp_probe_command(&exe);
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| ProbeFailure::new("spawn", e.to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ProbeFailure::new("spawn", "server stdout was not piped"))?;
        Ok(Self {
            child,
            reader: tokio::io::BufReader::new(stdout),
            next_id: 1,
        })
    }

    async fn send(&mut self, value: &serde_json::Value) -> Result<(), ProbeFailure> {
        use tokio::io::AsyncWriteExt;
        let stdin = self
            .child
            .stdin
            .as_mut()
            .ok_or_else(|| ProbeFailure::new("write", "server stdin is closed"))?;
        stdin
            .write_all(value.to_string().as_bytes())
            .await
            .map_err(|e| ProbeFailure::new("write", e.to_string()))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|e| ProbeFailure::new("write", e.to_string()))?;
        stdin
            .flush()
            .await
            .map_err(|e| ProbeFailure::new("write", e.to_string()))?;
        Ok(())
    }

    async fn request(
        &mut self,
        id: i64,
        step: &'static str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, ProbeFailure> {
        use tokio::io::AsyncBufReadExt;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await
        .map_err(|e| ProbeFailure::new(step, e.message))?;

        loop {
            let mut line = String::new();
            let read = self
                .reader
                .read_line(&mut line)
                .await
                .map_err(|e| ProbeFailure::new(step, e.to_string()))?;
            if read == 0 {
                let stderr = read_child_stderr(&mut self.child).await;
                let suffix = if stderr.is_empty() {
                    "server closed stdout before responding".to_string()
                } else {
                    format!("server closed stdout before responding: {stderr}")
                };
                return Err(ProbeFailure::new(step, suffix));
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if value.get("id").and_then(|value| value.as_i64()) == Some(id) {
                if let Some(error) = value.get("error") {
                    return Err(ProbeFailure::new(step, error.to_string()));
                }
                return Ok(value);
            }
        }
    }

    async fn initialize(&mut self) -> Result<(), ProbeFailure> {
        self.request(
            0,
            "initialize",
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "prview-probe", "version": env!("CARGO_PKG_VERSION") },
            }),
        )
        .await?;
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        }))
        .await
        .map_err(|e| ProbeFailure::new("initialize", e.message))
    }

    async fn list_tools(&mut self) -> Result<serde_json::Value, ProbeFailure> {
        let id = self.next_id;
        self.next_id += 1;
        self.request(id, "tools/list", "tools/list", json!({}))
            .await
    }

    async fn call_health(&mut self) -> Result<serde_json::Value, ProbeFailure> {
        let id = self.next_id;
        self.next_id += 1;
        self.request(
            id,
            "health",
            "tools/call",
            json!({ "name": "health", "arguments": {} }),
        )
        .await
    }
}

async fn read_child_stderr(child: &mut tokio::process::Child) -> String {
    use tokio::io::AsyncReadExt;
    let Some(stderr) = child.stderr.as_mut() else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = stderr.read_to_end(&mut buf).await;
    String::from_utf8_lossy(&buf).trim().to_string()
}

async fn run_probe() -> Result<ProbeReport, ProbeFailure> {
    let started = std::time::Instant::now();
    let mut session = ProbeSession::start().await?;
    session.initialize().await?;

    let tools_response = session.list_tools().await?;
    let tools = tools_response["result"]["tools"]
        .as_array()
        .ok_or_else(|| ProbeFailure::new("tools/list", "missing result.tools array"))?;

    let health_response = session.call_health().await?;
    if health_response["result"]["isError"].as_bool() == Some(true) {
        return Err(ProbeFailure::new(
            "health",
            format!(
                "health returned isError=true: {}",
                health_response["result"]
            ),
        ));
    }
    let text = health_response["result"]["content"][0]["text"]
        .as_str()
        .ok_or_else(|| ProbeFailure::new("health", "missing text content"))?;
    let body: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| ProbeFailure::new("health", format!("invalid JSON body: {e}")))?;
    let version = body["version"]
        .as_str()
        .ok_or_else(|| ProbeFailure::new("health", "missing version"))?;
    let schema_version = body["schema_version"]
        .as_str()
        .ok_or_else(|| ProbeFailure::new("health", "missing schema_version"))?;

    Ok(ProbeReport {
        ok: true,
        version: version.to_string(),
        schema_version: schema_version.to_string(),
        tools: tools.len(),
        response_ms: started.elapsed().as_millis(),
    })
}

/// Run a bounded self-smoke of `prview mcp`.
pub async fn probe(json_output: bool) -> anyhow::Result<()> {
    let timeout = std::time::Duration::from_secs(10);
    match tokio::time::timeout(timeout, run_probe()).await {
        Ok(Ok(report)) => {
            if json_output {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("prview mcp probe ok");
                println!("version: {}", report.version);
                println!("schema_version: {}", report.schema_version);
                println!("tools: {}", report.tools);
                println!("response_ms: {}", report.response_ms);
            }
            Ok(())
        }
        Ok(Err(err)) => {
            if json_output {
                let body = ProbeFailureBody {
                    ok: false,
                    step: err.step.to_string(),
                    error: err.message.clone(),
                    timeout_s: timeout.as_secs(),
                };
                println!("{}", serde_json::to_string_pretty(&body)?);
            }
            anyhow::bail!("MCP probe failed at {}: {}", err.step, err.message)
        }
        Err(_) => {
            if json_output {
                let body = ProbeFailureBody {
                    ok: false,
                    step: "timeout".to_string(),
                    error: format!("probe exceeded {}s timeout", timeout.as_secs()),
                    timeout_s: timeout.as_secs(),
                };
                println!("{}", serde_json::to_string_pretty(&body)?);
            }
            anyhow::bail!("MCP probe timed out after {}s", timeout.as_secs())
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn project_execution_mcp_consent_defaults_false_and_rejects_non_booleans() {
        let absent: super::RunReviewArgs =
            serde_json::from_value(serde_json::json!({"repo":"/fixture"})).unwrap();
        assert!(!absent.allow_project_execution);
        for value in [serde_json::json!(false), serde_json::json!(true)] {
            let args: super::RunReviewArgs = serde_json::from_value(
                serde_json::json!({"repo":"/fixture", "allow_project_execution":value}),
            )
            .unwrap();
            assert_eq!(args.allow_project_execution, value.as_bool().unwrap());
        }
        for value in [
            serde_json::json!("true"),
            serde_json::json!(1),
            serde_json::Value::Null,
        ] {
            assert!(
                serde_json::from_value::<super::RunReviewArgs>(
                    serde_json::json!({"repo":"/fixture", "allow_project_execution":value})
                )
                .is_err()
            );
        }
    }
    use super::*;

    #[tokio::test]
    async fn mcp_probe_rejects_libtest_instead_of_running_filtered_tests() {
        use clap::Parser;
        // The same invocation is valid for the real application.
        let cli = crate::Cli::try_parse_from(["prview", "mcp", "--stdio"])
            .expect("application accepts the probe command");
        assert!(matches!(cli.command, Some(crate::CliCommand::Mcp { .. })));

        let mut command = mcp_probe_command(&std::env::current_exe().unwrap());
        // Even if the guard regresses, --list prevents this regression test
        // from executing any child tests. A successful listing then fails below.
        command.arg("--list");
        command.kill_on_drop(true);
        let output = tokio::time::timeout(std::time::Duration::from_secs(3), command.output())
            .await
            .expect("harness rejects application arguments promptly")
            .expect("bounded probe child");
        assert!(
            !output.status.success(),
            "libtest must reject the app-only flag"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("stdio"), "{stderr}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("running "));
    }

    fn write_running_marker(run_dir: &std::path::Path, run_id_commit: &str, started_at: &str) {
        std::fs::write(
            read::running_marker_path(run_dir),
            serde_json::to_string(&read::RunningMarker {
                schema_version: read::RUNNING_MARKER_SCHEMA_VERSION,
                pid: std::process::id(),
                process_birth_id: Some(
                    crate::storage::process_birth_identity(std::process::id()).unwrap(),
                ),
                started_at: started_at.to_string(),
                profile: "deep".to_string(),
                commit: run_id_commit.to_string(),
                base_used: vec!["main".to_string()],
            })
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn running_summary_skips_missing_marker_and_reports_healthy_run() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();

        let healthy = base.join("20260704-healthy");
        std::fs::create_dir(&healthy).unwrap();
        write_running_marker(&healthy, "abcdef123456", "2026-07-04T00:00:02+00:00");

        let missing_marker = base.join("20260704-missing-marker");
        std::fs::create_dir(&missing_marker).unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink("20260704-healthy", base.join("latest")).unwrap();

        let status_probes = std::cell::Cell::new(0);

        let summary = running_run_summary_from_base_with(
            base,
            None,
            |_| {
                status_probes.set(status_probes.get() + 1);
                read::RunStatus::Running {
                    pid: std::process::id(),
                }
            },
            read::read_running_marker,
        )
        .unwrap();
        assert_eq!(summary["run_id"], serde_json::json!("20260704-healthy"));
        assert_eq!(summary["commit"], serde_json::json!("abcdef123456"));
        assert_eq!(status_probes.get(), 1);
    }
}
