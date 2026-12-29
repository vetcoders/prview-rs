//! Contract tests for the `prview mcp` stdio server.
//!
//! These drive the real binary over JSON-RPC on stdin/stdout, asserting the
//! wire contract from `2026-07-01-prview-mcp-v1-design.md`.

mod support;

use prview::git::git_cmd;
use prview::storage::RunEntry;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

// --- fixture git repo helpers -------------------------------------------------

/// Route every fixture git invocation through `git_cmd()` — the same isolated
/// builder production uses. The doctrine is "production and test code alike":
/// a raw `Command::new("git")` here would inherit a poisoned `GIT_*` env from
/// the parent (hook/editor/worktree) and could silently retarget the fixture
/// setup at the wrong repository.
fn run_git(repo: &Path, args: &[&str]) {
    let status = git_cmd()
        .args(args)
        .current_dir(repo)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

/// Short HEAD sha of `repo`, read through the isolated git builder.
fn git_short_head(repo: &Path) -> String {
    let out = git_cmd()
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(repo)
        .output()
        .expect("rev-parse HEAD");
    assert!(
        out.status.success(),
        "rev-parse HEAD failed in {}: {}",
        repo.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A fixture repo on branch `feature` (one commit) diffable against the named base.
fn fixture_repo_with_base(base_branch: &str, origin_head: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    run_git(repo, &["init", "-b", base_branch]);
    run_git(repo, &["config", "user.email", "test@test.com"]);
    run_git(repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-m", "init"]);
    if origin_head {
        run_git(
            repo,
            &[
                "update-ref",
                &format!("refs/remotes/origin/{base_branch}"),
                "HEAD",
            ],
        );
        run_git(
            repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                &format!("refs/remotes/origin/{base_branch}"),
            ],
        );
    }
    run_git(repo, &["checkout", "-b", "feature"]);
    std::fs::write(repo.join("a.txt"), "hello world\n").unwrap();
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-m", "feature change"]);
    dir
}

/// A fixture repo on branch `feature` (one commit) diffable against `main`.
fn fixture_repo() -> tempfile::TempDir {
    fixture_repo_with_base("main", false)
}

/// A fixture where local `main` has drifted past `origin/main`, while the
/// feature branch is still based on `origin/main`.
fn fixture_repo_with_stale_local_default() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    run_git(repo, &["init", "-b", "main"]);
    run_git(repo, &["config", "user.email", "test@test.com"]);
    run_git(repo, &["config", "user.name", "Test"]);

    std::fs::write(repo.join("a.txt"), "base\n").unwrap();
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-m", "base"]);
    run_git(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    run_git(
        repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );

    run_git(repo, &["checkout", "-b", "feature"]);
    std::fs::write(repo.join("feature.txt"), "feature\n").unwrap();
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-m", "feature change"]);

    run_git(repo, &["checkout", "main"]);
    std::fs::write(repo.join("local.txt"), "local drift\n").unwrap();
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-m", "local main drift"]);
    run_git(repo, &["checkout", "feature"]);
    dir
}

/// Run a synchronous quick review to completion, registering it under `home`.
fn run_quick_review(repo: &Path, home: &Path) {
    let environment = support::ContractEnvironment::new();
    let status = environment
        .command()
        .current_dir(repo)
        .args([
            "--quick",
            "--no-fetch",
            "--local-only",
            "--no-dashboard",
            "--no-zip",
            "feature",
            "main",
        ])
        .env("PRVIEW_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run prview --quick");
    // prview exits non-zero when the gate blocks; the pack is still produced.
    let _ = status;
}

/// Plant a synthetic completed run directory (RUN.json + SANITY.json +
/// MERGE_GATE + optional SARIF) under the standard storage layout, then publish
/// its exact id/path in the durable run index. This keeps focused MCP contract
/// fixtures on the same completion boundary as a real review.
fn plant_completed_run(
    home: &Path,
    repo_name: &str,
    branch_key: &str,
    run_id: &str,
    merge_gate: &serde_json::Value,
    sarif: Option<&serde_json::Value>,
) -> std::path::PathBuf {
    let run_dir = home
        .join("runs")
        .join(repo_name)
        .join(branch_key)
        .join(run_id);
    let summary = run_dir.join("00_summary");
    std::fs::create_dir_all(&summary).unwrap();
    std::fs::write(summary.join("RUN.json"), "{}").unwrap();
    std::fs::write(summary.join("SANITY.json"), "{}").unwrap();
    std::fs::write(
        summary.join("MERGE_GATE.json"),
        serde_json::to_string_pretty(merge_gate).unwrap(),
    )
    .unwrap();
    if let Some(sarif) = sarif {
        let ctx = run_dir.join("30_context");
        std::fs::create_dir_all(&ctx).unwrap();
        std::fs::write(
            ctx.join("INLINE_FINDINGS.sarif"),
            serde_json::to_string_pretty(sarif).unwrap(),
        )
        .unwrap();
    }
    let entry = RunEntry {
        id: run_id.to_string(),
        repo: repo_name.to_string(),
        branch: branch_key.to_string(),
        commit: "fixture".to_string(),
        path: run_dir.clone(),
        created_at: "2026-01-01T12:00:00Z".to_string(),
        quality_pass: true,
        merge_status: "ALLOW".to_string(),
        policy_mode: "warn".to_string(),
        checks_passed: 0,
        checks_failed: 0,
        files_changed: 0,
        size_bytes: 0,
        has_dashboard: false,
    };
    let mut index = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("index.jsonl"))
        .expect("open fixture run index");
    writeln!(index, "{}", serde_json::to_string(&entry).unwrap())
        .expect("publish fixture run index row");
    run_dir
}

fn plant_running_run(
    home: &Path,
    repo_name: &str,
    branch_key: &str,
    run_id: &str,
    commit: &str,
    base_used: &[&str],
) -> std::path::PathBuf {
    let run_dir = home
        .join("runs")
        .join(repo_name)
        .join(branch_key)
        .join(run_id);
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
        run_dir.join("RUNNING.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "pid": std::process::id(),
            "started_at": "2026-07-01T00:00:00Z",
            "profile": "deep",
            "commit": commit,
            "base_used": base_used,
        }))
        .unwrap(),
    )
    .unwrap();
    run_dir
}

fn repo_basename(repo: &Path) -> String {
    repo.file_name().unwrap().to_str().unwrap().to_string()
}

/// A live `prview mcp` process with an initialized MCP session.
struct McpSession {
    child: Child,
    responses: mpsc::Receiver<std::io::Result<String>>,
    next_id: i64,
    cleanup_result: Option<Result<(), String>>,
    _environment: support::ContractEnvironment,
}

impl McpSession {
    fn start(envs: &[(&str, &str)]) -> Self {
        Self::start_in(None, envs)
    }

    fn start_in(cwd: Option<&Path>, envs: &[(&str, &str)]) -> Self {
        let mut session = Self::spawn_server(cwd, envs);
        session.initialize("2024-11-05");
        session
    }

    fn spawn_server(cwd: Option<&Path>, envs: &[(&str, &str)]) -> Self {
        let environment = support::ContractEnvironment::new();
        let mut cmd = environment.bare_command();
        cmd.arg("mcp");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        Self::spawn_owned(cmd, environment)
    }

    /// Spawn a non-prview fixture root; its owned environment is unused but
    /// keeps the session shape identical to a real binary session.
    #[cfg(unix)]
    fn spawn(cmd: Command) -> Self {
        Self::spawn_owned(cmd, support::ContractEnvironment::new())
    }

    fn spawn_owned(mut cmd: Command, environment: support::ContractEnvironment) -> Self {
        // Keep the live MCP root as the ownership anchor until its separately
        // grouped deep review and tool descendants have been terminated.
        prview::proc::harden_std(&mut cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().expect("spawn MCP fixture");
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let (sender, responses) = mpsc::sync_channel(16);
        std::thread::spawn(move || {
            loop {
                let mut line = String::new();
                // Bound both one frame and the queue if a broken server emits
                // notifications continuously without answering our request.
                let result = match reader.by_ref().take(1_048_577).read_line(&mut line) {
                    Ok(0) => Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "server closed stdout before responding",
                    )),
                    Ok(n) if n > 1_048_576 => Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "MCP fixture response exceeds 1 MiB",
                    )),
                    Ok(_) => Ok(line),
                    Err(error) => Err(error),
                };
                let finished = result.is_err();
                if sender.send(result).is_err() || finished {
                    break;
                }
            }
        });
        Self {
            child,
            responses,
            next_id: 1,
            cleanup_result: None,
            _environment: environment,
        }
    }

    fn send(&mut self, req: &serde_json::Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", req).unwrap();
        stdin.flush().unwrap();
    }

    /// Send a request with the given id and read until its response arrives.
    fn request(&mut self, id: i64, method: &str, params: serde_json::Value) -> serde_json::Value {
        self.request_with_timeout(id, method, params, Duration::from_secs(130))
            .unwrap_or_else(|error| panic!("MCP request failed: {error}"))
    }

    fn request_with_timeout(
        &mut self,
        id: i64,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let deadline = Instant::now() + timeout;
        self.send(&serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params
        }));
        loop {
            if Instant::now() >= deadline {
                let cleanup = self.cleanup();
                return Err(format!(
                    "{method} response deadline exceeded ({timeout:?}); cleanup: {cleanup:?}"
                ));
            }
            let received = self
                .responses
                .recv_timeout(deadline.saturating_duration_since(Instant::now()));
            let line = match received {
                Ok(Ok(line)) => line,
                error => {
                    let cleanup = self.cleanup();
                    return Err(format!(
                        "{method} response failed within {timeout:?}: {error:?}; cleanup: {cleanup:?}"
                    ));
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let value: serde_json::Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if value.get("id").and_then(|v| v.as_i64()) == Some(id) {
                return Ok(value);
            }
        }
    }

    fn cleanup(&mut self) -> Result<(), String> {
        if let Some(result) = &self.cleanup_result {
            return result.clone();
        }
        let result = self.cleanup_owned_root();
        self.cleanup_result = Some(result.clone());
        result
    }

    fn cleanup_owned_root(&mut self) -> Result<(), String> {
        match self.child.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) => {
                return Err(format!(
                    "MCP root exited before descendant cleanup ({status}); live ancestry unavailable"
                ));
            }
            Err(error) => return Err(format!("cannot inspect owned MCP root: {error}")),
        }
        // This PID comes from our still-owned live Child. Terminate before
        // reaping: killing only MCP first would orphan the detached deep run.
        let contained = prview::proc::terminate_hardened_process_tree(self.child.id());
        if !contained {
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) if contained => return Ok(()),
                Ok(Some(_)) => return Err("MCP descendant containment was not confirmed".into()),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(None) => return Err("owned MCP root did not reap within 2s".into()),
                Err(error) => return Err(format!("cannot reap owned MCP root: {error}")),
            }
        }
    }

    fn initialize(&mut self, version: &str) -> serde_json::Value {
        let init = self.request(
            0,
            "initialize",
            serde_json::json!({
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }),
        );
        self.send(&serde_json::json!({
            "jsonrpc": "2.0", "method": "notifications/initialized"
        }));
        init
    }

    fn list_tools(&mut self) -> serde_json::Value {
        let id = self.next_id;
        self.next_id += 1;
        self.request(id, "tools/list", serde_json::json!({}))
    }

    /// Call a tool and return the full `result` object (has `content`, `isError`).
    fn call_tool(&mut self, name: &str, arguments: serde_json::Value) -> serde_json::Value {
        let id = self.next_id;
        self.next_id += 1;
        let resp = self.request(
            id,
            "tools/call",
            serde_json::json!({"name": name, "arguments": arguments}),
        );
        resp["result"].clone()
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            if std::thread::panicking() {
                eprintln!("MCP fixture cleanup failed during unwind: {error}");
            } else {
                panic!("MCP fixture cleanup failed: {error}");
            }
        }
    }
}

/// Inert in the ordinary suite; the parent runs only this exact test. Every
/// process also has a natural 10s lifetime if the harness containment regresses.
#[cfg(unix)]
#[test]
fn mcp_harness_stalled_tree_fixture() {
    let Some(pidfile) = std::env::var_os("PRVIEW_MCP_HARNESS_PIDFILE") else {
        return;
    };
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            "sleep 10 & printf '%s %s\\n' \"$$\" \"$!\" > \"$1\"; wait",
            "mcp-harness-descendant",
        ])
        .arg(pidfile);
    prview::proc::harden_std(&mut command);
    let mut child = process_wrap::std::CommandWrap::from(command)
        .spawn()
        .expect("spawn finite separate-group fixture");
    // The request deliberately receives no JSON-RPC response. The descendant
    // stays a direct child, like the deep review's detached waiter contract.
    let deadline = Instant::now() + Duration::from_secs(11);
    while Instant::now() < deadline {
        if child
            .inner_mut()
            .try_wait()
            .expect("probe finite fixture")
            .is_some()
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let cleanup = prview::proc::terminate_and_reap_owned_std_child(child.as_mut());
    panic!("finite descendant exceeded its natural lifetime; cleanup confirmed: {cleanup}");
}

#[cfg(unix)]
fn stalled_tree_session() -> (McpSession, tempfile::TempDir, Vec<i32>) {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("descendants.pids");
    let mut command = Command::new(std::env::current_exe().expect("current test binary"));
    command
        .args(["--exact", "mcp_harness_stalled_tree_fixture", "--nocapture"])
        .env("PRVIEW_MCP_HARNESS_PIDFILE", &pidfile);
    let session = McpSession::spawn(command);
    let deadline = Instant::now() + Duration::from_secs(2);
    let descendants = loop {
        if let Ok(contents) = std::fs::read_to_string(&pidfile)
            && contents.ends_with('\n')
            && let Ok(pids) = contents
                .split_whitespace()
                .map(str::parse::<i32>)
                .collect::<Result<Vec<_>, _>>()
            && pids.len() == 2
            && pids.iter().all(|pid| *pid > 0)
        {
            break pids;
        }
        assert!(
            Instant::now() < deadline,
            "fixture did not publish its tree"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let root = session.child.id() as i32;
    // SAFETY: these read-only queries concern only the fixture-owned PIDs.
    assert_eq!(unsafe { libc::getpgid(root) }, root);
    assert_eq!(unsafe { libc::getpgid(descendants[0]) }, descendants[0]);
    assert_eq!(unsafe { libc::getpgid(descendants[1]) }, descendants[0]);
    assert_ne!(descendants[0], root);
    let mut pids = vec![root];
    pids.extend(descendants);
    (session, dir, pids)
}

#[cfg(unix)]
fn assert_harness_tree_terminated(pids: &[i32]) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if pids.iter().enumerate().all(|(index, pid)| {
            // SAFETY: signal 0 only probes the finite fixture-owned PID.
            let absent = (unsafe { libc::kill(*pid, 0) }) == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            if absent {
                return true;
            }
            // The direct root must have been reaped by our Child handle.
            if index == 0 {
                return false;
            }
            #[cfg(target_os = "linux")]
            {
                // Linux may retain an orphan zombie until its adopter reaps
                // it. That proves termination, not reaping by this harness.
                match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                    Ok(stat) => {
                        stat.rsplit_once(") ")
                            .and_then(|(_, fields)| fields.split_whitespace().next())
                            == Some("Z")
                    }
                    Err(error) => error.kind() == std::io::ErrorKind::NotFound,
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                false
            }
        }) {
            return;
        }
        assert!(Instant::now() < deadline, "fixture tree survived: {pids:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn mcp_harness_response_deadline_cleans_detached_tree() {
    let (mut session, _dir, pids) = stalled_tree_session();
    let started = Instant::now();
    let error = session
        .request_with_timeout(
            42,
            "stalled",
            serde_json::json!({}),
            Duration::from_millis(150),
        )
        .expect_err("a stalled response must reach the request deadline");
    assert!(error.contains("150ms"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!(session.cleanup_result, Some(Ok(())));
    assert_harness_tree_terminated(&pids);
    drop(session);
}

#[cfg(unix)]
#[test]
fn mcp_harness_drop_cleans_detached_tree() {
    let (session, _dir, pids) = stalled_tree_session();
    drop(session);
    assert_harness_tree_terminated(&pids);
}

#[cfg(unix)]
#[test]
fn mcp_harness_exited_root_does_not_claim_containment() {
    let mut session = McpSession::spawn(Command::new("true"));
    session
        .responses
        .recv_timeout(Duration::from_secs(2))
        .expect("finite root closes stdout")
        .expect_err("EOF is reported by the reader");
    let deadline = Instant::now() + Duration::from_secs(2);
    while session
        .child
        .try_wait()
        .expect("probe exiting root")
        .is_none()
    {
        assert!(Instant::now() < deadline, "true fixture did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    let error = session
        .cleanup()
        .expect_err("lost ancestry is not containment");
    assert!(error.contains("live ancestry unavailable"), "{error}");
    // A normal test must fail on this cleanup error; Drop must not hide it.
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(session))).is_err());
}

#[cfg(unix)]
#[test]
fn mcp_harness_expired_deadline_rejects_queued_response() {
    let mut command = Command::new("sleep");
    command.arg("10");
    let mut session = McpSession::spawn(command);
    let (sender, responses) = mpsc::sync_channel(1);
    sender
        .send(Ok("{\"id\":42,\"result\":{}}\n".to_string()))
        .unwrap();
    session.responses = responses;
    let error = session
        .request_with_timeout(42, "queued", serde_json::json!({}), Duration::ZERO)
        .expect_err("an already queued response cannot extend the deadline");
    assert!(error.contains("deadline exceeded"), "{error}");
    assert_eq!(session.cleanup_result, Some(Ok(())));
}

/// Parse the JSON body a tool wrote into its first text content block.
fn tool_body(result: &serde_json::Value) -> serde_json::Value {
    let text = result["content"][0]["text"]
        .as_str()
        .expect("tool result text content");
    serde_json::from_str(text).expect("tool body is JSON")
}

fn is_error(result: &serde_json::Value) -> bool {
    result["isError"].as_bool().unwrap_or(false)
}

fn repo_root() -> String {
    env!("CARGO_MANIFEST_DIR").to_string()
}

#[test]
fn embedded_server_and_tool_results_use_the_same_sdk() {
    use prview::mcp::{PrviewMcp, types};
    use rmcp::{ServerHandler, model::CallToolResult};
    use serde_json::Value;

    fn assert_handler<T: ServerHandler>() {}
    assert_handler::<PrviewMcp>();
    let _: fn(types::ToolError) -> CallToolResult = types::ToolError::into_result;
    let _: fn(Value) -> CallToolResult = types::tool_success;
    let _: fn(&str, &str, Value) -> CallToolResult = types::tool_error;
}

#[test]
fn mcp_initialize_and_lists_six_tools() {
    for version in ["2024-11-05", "2025-11-25"] {
        assert_mcp_handshake(version);
    }
}

fn assert_mcp_handshake(version: &str) {
    // Inspect the initial response on a fresh connection, without sending
    // initialize a second time on an already negotiated session.
    let mut s = McpSession::spawn_server(None, &[]);
    let init = s.initialize(version);
    assert_eq!(init["result"]["protocolVersion"], version, "{init}");
    assert_eq!(
        init["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "{init}"
    );
    assert_eq!(
        init["result"]["serverInfo"]["name"].as_str(),
        Some("prview"),
        "serverInfo.name should be prview: {init}"
    );

    let tools = s.list_tools();
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 6, "unexpected tool list: {names:?}");
    for expected in [
        "health",
        "state",
        "run_review",
        "verdict",
        "findings",
        "read_artifact",
    ] {
        assert!(names.contains(&expected), "missing tool {expected}");
    }
}

/// Contract §9: a review over MCP narrows its test suites like any local run,
/// and a caller who needs everything has to be able to say so. The argument is
/// optional and defaults to false, so every existing client keeps working.
#[test]
fn run_review_offers_the_full_tests_argument() {
    let mut s = McpSession::start(&[]);
    let tools = s.list_tools();
    let run_review = tools["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|tool| tool["name"].as_str() == Some("run_review"))
        .expect("run_review is published");

    let schema = &run_review["inputSchema"];
    let full_tests = &schema["properties"]["full_tests"];
    assert!(
        !full_tests.is_null(),
        "run_review must publish a full_tests argument: {schema}"
    );
    let declared_type = full_tests["type"].as_str();
    assert!(
        declared_type == Some("boolean")
            || full_tests["type"]
                .as_array()
                .is_some_and(|types| types.iter().any(|t| t.as_str() == Some("boolean"))),
        "full_tests must be a boolean: {full_tests}"
    );
    let required: Vec<&str> = schema["required"]
        .as_array()
        .map(|items| items.iter().filter_map(|i| i.as_str()).collect())
        .unwrap_or_default();
    assert!(
        !required.contains(&"full_tests"),
        "full_tests must stay optional: {schema}"
    );
    assert!(
        run_review["description"]
            .as_str()
            .unwrap_or_default()
            .contains("full_tests"),
        "the tool description must tell a caller the argument exists: {run_review}"
    );
}

#[test]
fn health_without_repo_has_null_deps_repo() {
    let mut s = McpSession::start(&[]);
    let result = s.call_tool("health", serde_json::json!({}));
    assert!(!is_error(&result), "health must not error: {result}");
    let body = tool_body(&result);
    assert_eq!(body["schema_version"], "prview.mcp.v1");
    assert_eq!(body["protocol"], "prview.mcp.v1");
    assert!(body["version"].as_str().is_some());
    assert!(body["deps_global"]["git"].is_boolean());
    assert!(
        body["deps_repo"].is_null(),
        "deps_repo must be null: {body}"
    );
}

#[test]
fn health_with_repo_reports_profile() {
    let fixture = fixture_repo();
    std::fs::write(
        fixture.path().join("Cargo.toml"),
        "[package]\nname = \"health-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir(fixture.path().join("src")).unwrap();
    std::fs::write(fixture.path().join("src/lib.rs"), "pub fn example() {}\n").unwrap();
    run_git(fixture.path(), &["add", "Cargo.toml", "src/lib.rs"]);
    run_git(fixture.path(), &["commit", "-m", "add Rust fixture"]);
    let mut s = McpSession::start(&[]);
    let result = s.call_tool("health", serde_json::json!({"repo": fixture.path()}));
    assert!(!is_error(&result));
    let body = tool_body(&result);
    // The fixture is Rust-only, independent of this repository's UI assets.
    assert_eq!(body["deps_repo"]["profile"], "Rust");
    assert!(body["deps_repo"]["tools"]["cargo"].is_boolean());
}

#[test]
fn state_on_repo_reports_branch() {
    let home = tempfile::tempdir().unwrap();
    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);
    let result = s.call_tool("state", serde_json::json!({"repo": repo_root()}));
    assert!(!is_error(&result), "state must not error: {result}");
    let body = tool_body(&result);
    assert_eq!(body["schema_version"], "prview.mcp.v1");
    assert!(
        body["branch"]
            .as_str()
            .map(|b| !b.is_empty())
            .unwrap_or(false),
        "branch must be non-empty: {body}"
    );
    assert!(body["commit"].as_str().is_some());
    // Fresh PRVIEW_HOME → no runs recorded for HEAD.
    assert!(body["latest_run_for_head"].is_null());
}

#[test]
fn run_review_quick_completes_and_verdict_reads_it() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);

    let result = s.call_tool(
        "run_review",
        serde_json::json!({"repo": repo.path().to_str().unwrap(), "profile": "quick"}),
    );
    assert!(
        !is_error(&result),
        "run_review quick must not error: {result}"
    );
    let body = tool_body(&result);
    assert_eq!(body["status"], "completed");
    assert_eq!(body["schema_version"], "prview.mcp.v1");
    let run_id = body["run_id"].as_str().expect("run_id").to_string();
    assert!(body["verdict"].as_str().is_some());
    assert!(body["enforcement_disposition"].as_str().is_some());
    assert!(body["stats"]["files_changed"].is_number());
    let pack = body["artifact_paths"]["pack"].as_str().expect("pack path");
    assert!(
        Path::new(pack)
            .join("00_summary")
            .join("MERGE_GATE.json")
            .exists(),
        "pack MERGE_GATE.json must exist on disk"
    );

    // verdict by explicit run_id resolves the same completed run.
    let v = s.call_tool(
        "verdict",
        serde_json::json!({"repo": repo.path().to_str().unwrap(), "run_id": run_id}),
    );
    let vbody = tool_body(&v);
    assert_eq!(vbody["status"], "completed");
    assert_eq!(vbody["run_id"], run_id);
    assert_eq!(
        vbody["enforcement_disposition"], body["enforcement_disposition"],
        "quick completion and verdict readback must expose one stored disposition"
    );
}

#[test]
fn run_review_without_base_uses_origin_head_default_branch() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo_with_base("visits-1404", true);
    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);

    let state = tool_body(&s.call_tool(
        "state",
        serde_json::json!({"repo": repo.path().to_str().unwrap()}),
    ));
    assert_eq!(state["default_branch"], "origin/visits-1404");
    assert_eq!(state["base_fallback"], false);

    let result = s.call_tool(
        "run_review",
        serde_json::json!({"repo": repo.path().to_str().unwrap(), "profile": "quick"}),
    );
    assert!(
        !is_error(&result),
        "run_review quick must not error: {result}"
    );
    let body = tool_body(&result);
    assert_eq!(body["status"], "completed");
    assert_eq!(body["base_used"], serde_json::json!(["origin/visits-1404"]));
    assert_eq!(body["base_fallback"], false);
}

#[test]
fn run_review_distinguishes_automatic_and_explicit_same_origin_base() {
    let repo = fixture_repo_with_base("main", true);
    run_git(repo.path(), &["checkout", "main"]);
    std::fs::write(
        repo.path().join(".prview-policy.yml"),
        "version: 1\nmode: warn\ndefault_severity: ignore\n",
    )
    .unwrap();
    run_git(repo.path(), &["add", ".prview-policy.yml"]);
    run_git(
        repo.path(),
        &["commit", "-m", "ignore unrelated fixture signals"],
    );
    run_git(
        repo.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    for explicit in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);
        let mut args = serde_json::json!({"repo":repo.path(), "profile":"quick", "allow_project_execution":true});
        if explicit {
            args["base"] = "origin/main".into();
        }
        let result = s.call_tool("run_review", args);
        assert!(!is_error(&result), "{result}");
        let body = tool_body(&result);
        assert_eq!(body["base_used"], serde_json::json!(["origin/main"]));
        let pack = Path::new(body["artifact_paths"]["pack"].as_str().unwrap());
        let read = |name: &str| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(pack.join(name)).unwrap()).unwrap()
        };
        let gate = read("00_summary/MERGE_GATE.json");
        assert_eq!(gate["review_range"]["explicit_bases"], explicit);
        assert_eq!(
            gate["review_range"]["comparisons"][0]["status"],
            "self_diff"
        );
        assert_eq!(
            gate["decision"]["verdict"],
            if explicit { "CONDITIONAL" } else { "PASS" }
        );
        assert_eq!(gate["review_range"], read("report.json")["review_range"]);
        assert_eq!(
            gate["review_range"],
            read("00_summary/PROVENANCE.json")["review_range"]
        );
    }
}

#[test]
fn run_review_without_base_uses_remote_origin_head_not_stale_local_main() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo_with_stale_local_default();
    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);

    let result = s.call_tool(
        "run_review",
        serde_json::json!({"repo": repo.path().to_str().unwrap(), "profile": "quick"}),
    );
    assert!(
        !is_error(&result),
        "run_review quick must not error: {result}"
    );
    let body = tool_body(&result);
    assert_eq!(body["status"], "completed");
    assert_eq!(body["base_used"], serde_json::json!(["origin/main"]));
    assert_eq!(body["base_fallback"], false);
    assert_eq!(body["stats"]["files_changed"], 1);
}

#[test]
fn run_review_without_detectable_default_uses_fallback_with_caveat() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);

    let result = s.call_tool(
        "run_review",
        serde_json::json!({"repo": repo.path().to_str().unwrap(), "profile": "quick"}),
    );
    assert!(
        !is_error(&result),
        "run_review quick must not error: {result}"
    );
    let body = tool_body(&result);
    assert_eq!(body["status"], "completed");
    assert_eq!(body["base_used"], serde_json::json!(["main"]));
    assert_eq!(body["base_fallback"], true);
    let caveats = body["caveats"].as_array().expect("caveats");
    assert!(
        caveats.iter().any(|c| c
            .as_str()
            .map(|s| s.contains("base_fallback"))
            .unwrap_or(false)),
        "fallback caveat required: {body}"
    );
}

#[test]
fn run_review_quick_timeout_suggests_deep_and_does_not_stay_running() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    let mut s = McpSession::start(&[
        ("PRVIEW_HOME", home.path().to_str().unwrap()),
        ("PRVIEW_MCP_QUICK_BUDGET_MS", "1"),
    ]);

    let result = s.call_tool(
        "run_review",
        serde_json::json!({"repo": repo.path().to_str().unwrap(), "profile": "quick"}),
    );
    assert!(is_error(&result), "quick timeout must fail loud: {result}");
    let body = tool_body(&result);
    assert_eq!(body["error_class"], "run_timeout");
    assert_eq!(body["retry_hint"]["profile"], "deep");
    assert_eq!(body["base_used"], serde_json::json!(["main"]));
    let run_id = body["run_id"].as_str().expect("run_id").to_string();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let final_status = loop {
        let verdict = tool_body(&s.call_tool(
            "verdict",
            serde_json::json!({"repo": repo.path().to_str().unwrap(), "run_id": run_id}),
        ));
        let status = verdict["status"].as_str().unwrap_or("").to_string();
        if status != "running" || std::time::Instant::now() >= deadline {
            break status;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert_ne!(
        final_status, "running",
        "timed-out quick run must not stay running forever"
    );
}

#[test]
fn run_review_deep_returns_running_then_completes() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);

    let result = s.call_tool(
        "run_review",
        serde_json::json!({"repo": repo.path().to_str().unwrap(), "profile": "deep"}),
    );
    assert!(
        !is_error(&result),
        "run_review deep must not error: {result}"
    );
    let body = tool_body(&result);
    assert_eq!(body["status"], "running");
    let run_id = body["run_id"].as_str().expect("run_id").to_string();

    // Poll verdict until the detached deep run completes. This drives a real
    // detached subprocess (a full prview deep run), which alone takes ~18-22s
    // and is starved further under the parallel pre-push suite. Bound the wait
    // on a generous wall clock (not a fixed iteration count) with exponential
    // backoff, so a fast completion is caught promptly while a load-slowed run
    // still has headroom before the deadline. This is the one e2e deep-lifecycle
    // test and stays in the default suite.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let mut backoff = std::time::Duration::from_millis(250);
    let final_status = loop {
        let v = s.call_tool(
            "verdict",
            serde_json::json!({"repo": repo.path().to_str().unwrap(), "run_id": run_id}),
        );
        let vbody = tool_body(&v);
        let status = vbody["status"].as_str().unwrap_or("").to_string();
        if status == "completed" || std::time::Instant::now() >= deadline {
            break status;
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(std::time::Duration::from_secs(3));
    };
    assert_eq!(
        final_status, "completed",
        "deep run must reach completed within the 120s deadline"
    );
}

#[test]
fn run_review_single_active_run_is_locked() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();

    // Plant a live RUNNING marker for this repo/branch (feature) so the guard
    // must reject a second run_review. pid = this test process (alive).
    let repo_name = Path::new(repo.path())
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let active_dir = home
        .path()
        .join("runs")
        .join(&repo_name)
        .join("feature")
        .join("20260101-000000");
    std::fs::create_dir_all(&active_dir).unwrap();
    let marker = serde_json::json!({
        "pid": std::process::id(),
        "started_at": "2026-07-01T00:00:00Z",
        "profile": "deep",
        "commit": "abc1234",
        "base_used": ["main"]
    });
    std::fs::write(active_dir.join("RUNNING.json"), marker.to_string()).unwrap();

    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);
    let result = s.call_tool(
        "run_review",
        serde_json::json!({"repo": repo.path().to_str().unwrap(), "profile": "quick"}),
    );
    assert!(is_error(&result), "second run must be locked");
    let body = tool_body(&result);
    assert_eq!(body["error_class"], "storage_locked");
    assert_eq!(body["active_run_id"], "20260101-000000");
    assert!(body["retry_after_ms"].is_number());
}

#[test]
fn polling_running_run_reports_in_progress_and_points_to_verdict() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    let repo_name = repo_basename(repo.path());
    let commit = git_short_head(repo.path());
    plant_running_run(
        home.path(),
        &repo_name,
        "feature",
        "20260101-010101",
        &commit,
        &["main"],
    );

    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);
    let repo_arg = repo.path().to_str().unwrap();

    let verdict = tool_body(&s.call_tool(
        "verdict",
        serde_json::json!({"repo": repo_arg, "run_id": "20260101-010101"}),
    ));
    assert_eq!(verdict["status"], "in_progress");
    assert_eq!(verdict["run_status"], "running");
    assert_eq!(verdict["started_at"], "2026-07-01T00:00:00Z");
    assert!(verdict["elapsed_s"].is_number());
    assert_eq!(verdict["base_used"], serde_json::json!(["main"]));

    let state = tool_body(&s.call_tool("state", serde_json::json!({"repo": repo_arg})));
    assert_eq!(state["latest_run_for_head"]["status"], "in_progress");
    assert_eq!(
        state["latest_run_for_head"]["started_at"],
        "2026-07-01T00:00:00Z"
    );
    assert!(state["latest_run_for_head"]["elapsed_s"].is_number());

    let findings = s.call_tool(
        "findings",
        serde_json::json!({"repo": repo_arg, "run_id": "20260101-010101"}),
    );
    assert!(is_error(&findings), "findings on running run must error");
    let findings_body = tool_body(&findings);
    assert_eq!(findings_body["error_class"], "stale_run");
    assert!(
        findings_body["message"]
            .as_str()
            .map(|m| m.contains("verdict(run_id)"))
            .unwrap_or(false),
        "message must point callers at verdict polling: {findings_body}"
    );

    let artifact = s.call_tool(
        "read_artifact",
        serde_json::json!({
            "repo": repo_arg,
            "run_id": "20260101-010101",
            "artifact": "00_summary/MERGE_GATE.json"
        }),
    );
    assert!(is_error(&artifact), "artifact on running run must error");
    let artifact_body = tool_body(&artifact);
    assert_eq!(artifact_body["error_class"], "stale_run");
    assert!(
        artifact_body["message"]
            .as_str()
            .map(|m| m.contains("verdict(run_id)"))
            .unwrap_or(false),
        "message must point callers at verdict polling: {artifact_body}"
    );
}

/// mcp-1: `verdict` with NO run_id used to be index-only, so an in-flight deep
/// run (registered only on completion) was invisible — the client got a silent
/// `run_not_found` while a review was actively producing its pack. Resolution
/// now scans the on-disk tree for HEAD, matching the `state` tool.
#[test]
fn verdict_without_run_id_sees_in_flight_deep_run() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo(); // branch "feature"
    let repo_name = repo_basename(repo.path());
    let commit = git_short_head(repo.path());
    // A live deep run for HEAD, present on disk but NOT in the index.
    plant_running_run(
        home.path(),
        &repo_name,
        "feature",
        "20260101-020202",
        &commit,
        &["main"],
    );

    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);
    let repo_arg = repo.path().to_str().unwrap();

    // No run_id: must resolve the on-disk in-flight run, never a silent no-run.
    let result = s.call_tool("verdict", serde_json::json!({"repo": repo_arg}));
    assert!(
        !is_error(&result),
        "verdict without run_id must not fail loud while a run is in flight: {result}"
    );
    let body = tool_body(&result);
    assert_eq!(body["status"], "in_progress");
    assert_eq!(body["run_status"], "running");
    assert_eq!(body["run_id"], "20260101-020202");
    assert_eq!(body["schema_version"], "prview.mcp.v1");
}

#[test]
fn findings_and_read_artifact_on_completed_run() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);
    let run = s.call_tool(
        "run_review",
        serde_json::json!({"repo": repo.path().to_str().unwrap(), "profile": "quick"}),
    );
    let run_id = tool_body(&run)["run_id"].as_str().unwrap().to_string();

    // findings: honest structured page (may be empty for a quick review).
    let f = s.call_tool(
        "findings",
        serde_json::json!({"repo": repo.path().to_str().unwrap(), "run_id": run_id}),
    );
    assert!(!is_error(&f), "findings must not error: {f}");
    let fbody = tool_body(&f);
    assert!(fbody["items"].is_array());
    assert!(fbody["total"].is_number());

    // read_artifact: MERGE_GATE.json is readable on a completed run.
    let a = s.call_tool(
        "read_artifact",
        serde_json::json!({
            "repo": repo.path().to_str().unwrap(),
            "run_id": run_id,
            "artifact": "00_summary/MERGE_GATE.json"
        }),
    );
    assert!(!is_error(&a), "read_artifact must not error: {a}");
    let abody = tool_body(&a);
    assert!(
        abody["content"]
            .as_str()
            .map(|c| !c.is_empty())
            .unwrap_or(false)
    );
    assert!(abody["total_lines"].is_number());

    // R5: path traversal is refused as artifact_missing, no read.
    let escape = s.call_tool(
        "read_artifact",
        serde_json::json!({
            "repo": repo.path().to_str().unwrap(),
            "run_id": run_id,
            "artifact": "../../../etc/passwd"
        }),
    );
    assert!(is_error(&escape));
    assert_eq!(tool_body(&escape)["error_class"], "artifact_missing");
}

#[test]
fn verdict_on_completed_run_reports_decision() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    run_quick_review(repo.path(), home.path());

    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);
    let result = s.call_tool(
        "verdict",
        serde_json::json!({"repo": repo.path().to_str().unwrap()}),
    );
    assert!(!is_error(&result), "verdict must not error: {result}");
    let body = tool_body(&result);
    assert_eq!(body["schema_version"], "prview.mcp.v1");
    assert_eq!(body["status"], "completed");
    assert!(body["run_id"].as_str().is_some());
    assert!(
        body["commit"]
            .as_str()
            .map(|c| !c.is_empty())
            .unwrap_or(false)
    );
    assert!(body["merge_recommendation"].as_str().is_some());
    assert!(body["allow_merge"].is_boolean());
    assert!(
        matches!(
            body["enforcement_disposition"].as_str(),
            Some("clean" | "warnings_only" | "review_required" | "block")
        ),
        "MCP must expose the typed MERGE_GATE 2.3 disposition: {body}"
    );
    assert!(body["base_used"].is_array());
    let gates = body["gates"].as_array().expect("gates array");
    assert!(!gates.is_empty());
    for field in [
        "id",
        "name",
        "status",
        "execution_state",
        "outcome",
        "class",
        "severity",
        "policy_conclusion",
        "blocking",
        "merge_impact",
        "confidence_impact",
        "duration_secs",
        "cached",
        "reason",
        "evidence",
        "log",
    ] {
        assert!(
            gates[0].get(field).is_some(),
            "MCP gate row must preserve the complete MERGE_GATE field {field}"
        );
    }
}

#[test]
fn verdict_without_run_errors_run_not_found() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    // No review has been run under this PRVIEW_HOME.
    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);
    let result = s.call_tool(
        "verdict",
        serde_json::json!({"repo": repo.path().to_str().unwrap()}),
    );
    assert!(is_error(&result));
    let body = tool_body(&result);
    assert_eq!(body["error_class"], "run_not_found");
}

#[test]
fn verdict_normalizes_inconsistent_core_decision() {
    // R1: core emits allow_merge:true alongside a block recommendation. The MCP
    // adapter must return a coherent pair (block + allow_merge:false) and a
    // core_inconsistency caveat carrying the originals.
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    let repo_name = repo_basename(repo.path());
    plant_completed_run(
        home.path(),
        &repo_name,
        "feature",
        "20260101-120000",
        &serde_json::json!({
            "bases": ["main"],
            "decision": {
                "merge_recommendation": "block",
                "verdict": "BLOCK",
                "allow_merge": true,
                "blocking_issues": ["forced"],
                "review_caveats": []
            }
        }),
        None,
    );

    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);
    let v = s.call_tool(
        "verdict",
        serde_json::json!({"repo": repo.path().to_str().unwrap(), "run_id": "20260101-120000"}),
    );
    assert!(!is_error(&v), "verdict must not error: {v}");
    let body = tool_body(&v);
    assert_eq!(body["status"], "completed");
    assert_eq!(body["merge_recommendation"], "block");
    assert_eq!(body["allow_merge"], false, "allow_merge must be derived");
    let caveats = body["caveats"].as_array().expect("caveats");
    assert!(
        caveats.iter().any(|c| c
            .as_str()
            .map(|s| s.contains("core_inconsistency"))
            .unwrap_or(false)),
        "core_inconsistency caveat required: {body}"
    );
}

#[test]
fn verdict_after_new_commit_is_run_not_found() {
    // R3: a run recorded on commit A does not satisfy verdict once HEAD moves.
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    run_quick_review(repo.path(), home.path());

    // Move HEAD forward with a new commit.
    std::fs::write(repo.path().join("a.txt"), "hello world again\n").unwrap();
    run_git(repo.path(), &["add", "-A"]);
    run_git(repo.path(), &["commit", "-m", "second change"]);

    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);
    let v = s.call_tool(
        "verdict",
        serde_json::json!({"repo": repo.path().to_str().unwrap()}),
    );
    assert!(is_error(&v), "stale HEAD must not yield a verdict");
    assert_eq!(tool_body(&v)["error_class"], "run_not_found");

    // state must also report no run for the new HEAD.
    let st = s.call_tool(
        "state",
        serde_json::json!({"repo": repo.path().to_str().unwrap()}),
    );
    assert!(tool_body(&st)["latest_run_for_head"].is_null());
}

#[test]
fn findings_pagination_closes_the_set_without_duplicates() {
    let home = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    let repo_name = repo_basename(repo.path());
    let sarif = serde_json::json!({
        "version": "2.1.0",
        "runs": [{
            "results": [
                {"ruleId": "r1", "level": "error",
                 "message": {"text": "m1"},
                 "locations": [{"physicalLocation": {"artifactLocation": {"uri": "src/a.rs"}, "region": {"startLine": 1}}}]},
                {"ruleId": "r2", "level": "warning",
                 "message": {"text": "m2"},
                 "locations": [{"physicalLocation": {"artifactLocation": {"uri": "src/a.rs"}, "region": {"startLine": 2}}}]},
                {"ruleId": "r3", "level": "warning",
                 "message": {"text": "m3"},
                 "locations": [{"physicalLocation": {"artifactLocation": {"uri": "src/b.rs"}, "region": {"startLine": 3}}}]}
            ]
        }]
    });
    plant_completed_run(
        home.path(),
        &repo_name,
        "feature",
        "20260101-130000",
        &serde_json::json!({"bases": ["main"], "decision": {"verdict": "PASS", "merge_recommendation": "approve", "allow_merge": true}}),
        Some(&sarif),
    );

    let mut s = McpSession::start(&[("PRVIEW_HOME", home.path().to_str().unwrap())]);
    let repo_arg = repo.path().to_str().unwrap().to_string();

    // Walk the full set one item per page.
    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut total_seen = 0;
    for page_number in 0..3 {
        let mut args =
            serde_json::json!({"repo": repo_arg, "run_id": "20260101-130000", "limit": 1});
        if let Some(c) = &cursor {
            args["cursor"] = serde_json::json!(c);
        }
        let page = tool_body(&s.call_tool("findings", args));
        assert_eq!(page["total"], 3, "total stable across pages");
        let items = page["items"].as_array().unwrap();
        for it in items {
            seen.push(it["rule"].as_str().unwrap().to_string());
            total_seen += 1;
        }
        match page["next_cursor"].as_str() {
            Some(c) => {
                assert!(
                    page_number < 2,
                    "three fixture rows must finish in three pages"
                );
                assert_ne!(cursor.as_deref(), Some(c), "cursor must advance");
                cursor = Some(c.to_string());
            }
            None => break,
        }
    }
    assert_eq!(total_seen, 3, "cursor walk must cover the whole set once");
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 3, "no duplicates across pages");

    // Severity filter changes total to the post-filter set.
    let filtered = tool_body(&s.call_tool(
        "findings",
        serde_json::json!({"repo": repo_arg, "run_id": "20260101-130000", "severity": "warning"}),
    ));
    assert_eq!(filtered["total"], 2, "total reflects post-filter set");
}

#[test]
fn tools_list_is_fast() {
    let mut s = McpSession::start(&[]);
    // Warm the process, then measure a round trip.
    let _ = s.list_tools();
    let start = std::time::Instant::now();
    let _ = s.list_tools();
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(200),
        "tools/list latency {elapsed:?} exceeds 200ms budget"
    );
}

#[test]
fn server_works_from_foreign_cwd() {
    // Spawn-from-foreign-cwd: the server started with cwd = a scratch dir must
    // operate purely on the explicit `repo` arg, never on its own cwd.
    let home = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let repo = fixture_repo();
    let mut s = McpSession::start_in(
        Some(scratch.path()),
        &[("PRVIEW_HOME", home.path().to_str().unwrap())],
    );
    let result = s.call_tool(
        "state",
        serde_json::json!({"repo": repo.path().to_str().unwrap()}),
    );
    assert!(
        !is_error(&result),
        "state from foreign cwd must work: {result}"
    );
    assert_eq!(tool_body(&result)["branch"], "feature");
}

#[test]
fn fixture_git_is_hermetic_under_poisoned_env() {
    // git_cmd() strips inherited GIT_* so a poisoned parent env cannot retarget
    // git at the wrong repository. Prove it end-to-end in the contract suite:
    // with the MCP server's env poisoned to point GIT_DIR/GIT_WORK_TREE at a
    // *victim* repo, a `state` on the fixture must still report the fixture's
    // branch, and the victim must be left completely untouched.
    let home = tempfile::tempdir().unwrap();

    // Victim on a distinct branch: if the poison leaked, state would report it.
    let victim = tempfile::tempdir().unwrap();
    run_git(victim.path(), &["init", "-b", "victim-branch"]);
    run_git(victim.path(), &["config", "user.email", "victim@test.com"]);
    run_git(victim.path(), &["config", "user.name", "Victim"]);
    std::fs::write(victim.path().join("v.txt"), "victim\n").unwrap();
    run_git(victim.path(), &["add", "-A"]);
    run_git(victim.path(), &["commit", "-m", "victim init"]);
    let victim_head = git_short_head(victim.path());

    let repo = fixture_repo(); // branch "feature"
    let victim_git_dir = victim.path().join(".git");

    let mut s = McpSession::start(&[
        ("PRVIEW_HOME", home.path().to_str().unwrap()),
        ("GIT_DIR", victim_git_dir.to_str().unwrap()),
        ("GIT_WORK_TREE", victim.path().to_str().unwrap()),
    ]);
    let result = s.call_tool(
        "state",
        serde_json::json!({"repo": repo.path().to_str().unwrap()}),
    );
    assert!(
        !is_error(&result),
        "state under poisoned env must work: {result}"
    );
    assert_eq!(
        tool_body(&result)["branch"],
        "feature",
        "server must operate on the fixture, not the poisoned victim"
    );

    // Victim must be untouched: HEAD did not move.
    assert_eq!(
        git_short_head(victim.path()),
        victim_head,
        "victim HEAD must not move under a poisoned env"
    );
}

#[test]
fn state_on_relative_repo_errors_even_when_path_exists_under_cwd() {
    // Contract: the `repo` argument MUST be absolute; the server MUST NOT rely
    // on its own cwd. Spawn the server with a cwd that DOES contain a real git
    // repo under a relative path, then pass that relative path. It must still
    // fail loud (repo_not_found), proving the boundary rejects the path itself
    // rather than silently resolving it against the server's cwd.
    let scratch = tempfile::tempdir().unwrap();
    let nested = scratch.path().join("nested-repo");
    std::fs::create_dir_all(&nested).unwrap();
    run_git(&nested, &["init", "-b", "main"]);
    run_git(&nested, &["config", "user.email", "test@test.com"]);
    run_git(&nested, &["config", "user.name", "Test"]);
    std::fs::write(nested.join("a.txt"), "hello\n").unwrap();
    run_git(&nested, &["add", "-A"]);
    run_git(&nested, &["commit", "-m", "init"]);

    // Sanity: the relative path really does resolve to a git repo under cwd.
    assert!(scratch.path().join("nested-repo").join(".git").is_dir());

    let mut s = McpSession::start_in(Some(scratch.path()), &[]);
    let result = s.call_tool("state", serde_json::json!({"repo": "nested-repo"}));
    assert!(
        is_error(&result),
        "relative repo must be rejected: {result}"
    );
    let body = tool_body(&result);
    assert_eq!(body["error_class"], "repo_not_found");
    assert!(
        body["message"]
            .as_str()
            .map(|m| m.contains("absolute"))
            .unwrap_or(false),
        "message must name the absolute-path requirement: {body}"
    );
}

#[test]
fn state_on_missing_repo_errors_repo_not_found() {
    let mut s = McpSession::start(&[]);
    let result = s.call_tool(
        "state",
        serde_json::json!({"repo": "/tmp/prview-nonexistent-xyz"}),
    );
    assert!(is_error(&result), "must be a fail-loud error");
    let body = tool_body(&result);
    assert_eq!(body["error_class"], "repo_not_found");
    assert_eq!(body["schema_version"], "prview.mcp.v1");
}
