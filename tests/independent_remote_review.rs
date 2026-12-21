//! Remote caller-regression controls. Every repository and child is fixture-owned.
#![cfg(unix)]
use assert_cmd::prelude::*;
use prview::git::git_cmd;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn git(root: &Path, args: &[&str]) -> String {
    let output = git_cmd()
        .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath="])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn fixture(parent: &Path) -> (PathBuf, PathBuf) {
    let caller = parent.join("caller");
    fs::create_dir(&caller).unwrap();
    git(&caller, &["init", "-b", "main"]);
    git(&caller, &["config", "user.name", "Fixture"]);
    git(
        &caller,
        &["config", "user.email", "fixture@example.invalid"],
    );
    fs::write(caller.join("source.txt"), "base\n").unwrap();
    git(&caller, &["add", "source.txt"]);
    git(&caller, &["commit", "-m", "base"]);
    git(&caller, &["checkout", "-b", "topic"]);
    fs::write(caller.join("source.txt"), "target\n").unwrap();
    git(&caller, &["commit", "-am", "target"]);
    let base = git(&caller, &["rev-parse", "main"]);
    let target = git(&caller, &["rev-parse", "topic"]);
    git(&caller, &["update-ref", "refs/remotes/origin/main", &base]);
    git(
        &caller,
        &["update-ref", "refs/remotes/origin/topic", &target],
    );
    let foreign = caller.join(".claude/worktrees/agent-control");
    git(
        &caller,
        &[
            "worktree",
            "add",
            "-b",
            "foreign",
            foreign.to_str().unwrap(),
        ],
    );
    (caller, foreign)
}

fn command(caller: &Path, parent: &Path) -> Command {
    command_mode(caller, parent, true)
}

fn command_mode(caller: &Path, parent: &Path, quick: bool) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("prview"));
    cmd.arg("--allow-project-execution");
    cmd.current_dir(caller)
        .env("PRVIEW_HOME", parent.join("home"))
        .args([
            "topic",
            "main",
            "--remote",
            "--no-fetch",
            "--no-cache",
            "--skip-security",
            "--no-zip",
            "--no-dashboard",
            "--profile",
            "generic",
            "--no-color",
            "--deadline",
            "30s",
            "--output-dir",
        ])
        .arg(parent.join("pack"));
    if quick {
        cmd.arg("--quick");
    } else {
        cmd.args(["--deep", "--skip-tests", "--skip-lint", "--no-heuristics"]);
    }
    cmd
}

#[test]
#[cfg(target_os = "linux")]
fn non_utf8_caller_path_produces_execution_metadata_without_panicking() {
    use std::os::unix::ffi::OsStringExt;
    let parent = tempfile::tempdir().unwrap();
    let (caller, foreign) = fixture(parent.path());
    git(
        &caller,
        &["worktree", "remove", "--force", foreign.to_str().unwrap()],
    );
    let non_utf8 = parent
        .path()
        .join(std::ffi::OsString::from_vec(b"caller-\xff".to_vec()));
    fs::create_dir(&non_utf8).unwrap();
    let moved = non_utf8.join("caller");
    fs::rename(caller, &moved).unwrap();
    let before = fs::read(moved.join(".git/index")).unwrap();
    command(&moved, parent.path()).assert().success();
    let roots: serde_json::Value = serde_json::from_slice(
        &fs::read(parent.path().join("pack/00_summary/EXECUTION_ROOTS.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        roots["caller_root"],
        fs::canonicalize(&moved)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    );
    assert_eq!(roots["path_encoding"], "utf8_lossy_display");
    assert_eq!(fs::read(moved.join(".git/index")).unwrap(), before);
}

#[test]
fn remote_review_accepts_existing_nested_worktree_without_touching_caller_git() {
    assert_caller_provenance(true);
}

#[test]
fn remote_headless_review_records_dirty_caller_provenance() {
    assert_caller_provenance(false);
}

fn assert_caller_provenance(quick: bool) {
    let parent = tempfile::tempdir().unwrap();
    let (caller, foreign) = fixture(parent.path());
    let head = fs::read(caller.join(".git/HEAD")).unwrap();
    let index = fs::read(caller.join(".git/index")).unwrap();
    let inventory = git(&caller, &["worktree", "list", "--porcelain"]);
    fs::write(caller.join("source.txt"), "uncommitted caller bytes\n").unwrap();
    command_mode(&caller, parent.path(), quick)
        .assert()
        .success();
    assert_eq!(fs::read(caller.join(".git/HEAD")).unwrap(), head);
    assert_eq!(fs::read(caller.join(".git/index")).unwrap(), index);
    assert_eq!(
        git(&caller, &["worktree", "list", "--porcelain"]),
        inventory
    );
    assert_eq!(fs::read(foreign.join("source.txt")).unwrap(), b"target\n");
    let roots: serde_json::Value = serde_json::from_slice(
        &fs::read(parent.path().join("pack/00_summary/EXECUTION_ROOTS.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        roots["caller_root"],
        fs::canonicalize(&caller).unwrap().to_str().unwrap()
    );
    assert_ne!(roots["execution_repo"], roots["caller_root"]);
    assert_eq!(roots["host_write_confinement"], false);
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(parent.path().join("pack/report.json")).unwrap()).unwrap();
    assert_eq!(report["diff"]["stats"]["files_changed"], 1);
    let provenance: serde_json::Value = serde_json::from_slice(
        &fs::read(parent.path().join("pack/00_summary/PROVENANCE.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(provenance["operator_worktree"]["clean"], false);
    let digest = provenance["operator_worktree"]["status_digest"]
        .as_str()
        .unwrap();
    assert!(digest.starts_with("sha256:"));
    assert_ne!(
        digest,
        "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        provenance["worktree_head_sha"],
        git(&caller, &["rev-parse", "HEAD"])
    );
    let patch = fs::read_to_string(parent.path().join("pack/10_diff/full.patch")).unwrap();
    assert!(patch.contains("+target"));
    assert!(!patch.contains("uncommitted caller bytes"));
}

#[test]
fn remote_review_keeps_parallel_foreign_edits_without_changing_its_patch() {
    let parent = tempfile::tempdir().unwrap();
    let (caller, foreign) = fixture(parent.path());
    let bin = parent.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .unwrap();
    let shim = bin.join("git");
    fs::write(
        &shim,
        r#"#!/bin/sh
case "$*" in
  *"worktree add"*)
    : > "$PRVIEW_TEST_READY"
    n=0
    while [ ! -f "$PRVIEW_TEST_RELEASE" ]; do
      n=$((n+1)); [ "$n" -lt 1000 ] || exit 99
      /bin/sleep 0.01
    done
    ;;
esac
exec "$PRVIEW_TEST_REAL_GIT" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let ready = parent.path().join("ready");
    let release = parent.path().join("release");
    let mut cmd = command(&caller, parent.path());
    cmd.env("PATH", &bin)
        .env("PRVIEW_TEST_REAL_GIT", &real_git)
        .env("PRVIEW_TEST_READY", &ready)
        .env("PRVIEW_TEST_RELEASE", &release);
    let output_path = parent.path().join("child.stdout");
    let error_path = parent.path().join("child.stderr");
    let mut child = cmd
        .stdout(fs::File::create(&output_path).unwrap())
        .stderr(fs::File::create(&error_path).unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready.exists() && Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Release even on a failed ready assertion so the fixture never leaves a child.
    let admitted = ready.exists();
    if admitted {
        fs::write(caller.join("source.txt"), "parallel operator edit\n").unwrap();
        fs::write(foreign.join("source.txt"), "parallel agent edit\n").unwrap();
        fs::write(caller.join("new-operator-file.txt"), "operator data\n").unwrap();
    }
    fs::write(&release, "continue\n").unwrap();
    let status = child.wait().unwrap();
    assert!(
        admitted,
        "child never reached snapshot: {}",
        fs::read_to_string(&error_path).unwrap()
    );
    assert!(
        status.success(),
        "{}",
        fs::read_to_string(&error_path).unwrap()
    );
    assert_eq!(
        fs::read(caller.join("source.txt")).unwrap(),
        b"parallel operator edit\n"
    );
    assert_eq!(
        fs::read(foreign.join("source.txt")).unwrap(),
        b"parallel agent edit\n"
    );
    assert_eq!(
        fs::read(caller.join("new-operator-file.txt")).unwrap(),
        b"operator data\n"
    );
    let patch = fs::read_to_string(parent.path().join("pack/10_diff/full.patch")).unwrap();
    assert!(patch.contains("+target"));
    assert!(!patch.contains("parallel"));
}

#[test]
fn remote_only_no_fetch_reviews_unreferenced_target_and_base_shas_without_touching_caller() {
    let parent = tempfile::tempdir().unwrap();
    let (caller, _foreign) = fixture(parent.path());

    // Create two unreferenced commits in the caller's object store (neither is
    // reachable from any branch, tag, or HEAD) and configure a failing origin
    // upload-pack to prove --no-fetch never reaches out to origin.
    let source = git2::Repository::open(&caller).unwrap();
    let main_commit = source
        .find_reference("refs/heads/main")
        .unwrap()
        .peel_to_commit()
        .unwrap();
    let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();

    let base_blob = source.blob(b"unreferenced base content\n").unwrap();
    let mut base_builder = source
        .treebuilder(Some(&main_commit.tree().unwrap()))
        .unwrap();
    base_builder
        .insert("source.txt", base_blob, 0o100644)
        .unwrap();
    let base_tree = source.find_tree(base_builder.write().unwrap()).unwrap();
    let unref_base = source
        .commit(
            None,
            &sig,
            &sig,
            "unreferenced base",
            &base_tree,
            &[&main_commit],
        )
        .unwrap();

    let target_blob = source.blob(b"unreferenced target content\n").unwrap();
    let mut target_builder = source.treebuilder(Some(&base_tree)).unwrap();
    target_builder
        .insert("source.txt", target_blob, 0o100644)
        .unwrap();
    target_builder
        .insert("unref-only.txt", target_blob, 0o100644)
        .unwrap();
    let target_tree = source.find_tree(target_builder.write().unwrap()).unwrap();
    let unref_base_commit = source.find_commit(unref_base).unwrap();
    let unref_target = source
        .commit(
            None,
            &sig,
            &sig,
            "unreferenced target",
            &target_tree,
            &[&unref_base_commit],
        )
        .unwrap();

    let trap_marker = parent.path().join("origin-network-used");
    let trap_uploadpack = parent.path().join("trap-upload-pack");
    fs::write(
        &trap_uploadpack,
        format!(
            "#!/bin/sh\nprintf x >> '{}'\nexit 42\n",
            trap_marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&trap_uploadpack, fs::Permissions::from_mode(0o755)).unwrap();
    git(
        &caller,
        &[
            "remote",
            "add",
            "origin",
            &format!(
                "file://{}",
                parent.path().join("missing-upstream.git").display()
            ),
        ],
    );
    git(
        &caller,
        &[
            "config",
            "remote.origin.uploadpack",
            trap_uploadpack.to_str().unwrap(),
        ],
    );

    let head_before = fs::read(caller.join(".git/HEAD")).unwrap();
    let index_before = fs::read(caller.join(".git/index")).unwrap();
    let config_before = fs::read(caller.join(".git/config")).unwrap();
    let refs_before = git(&caller, &["show-ref"]);
    let status_before = git(&caller, &["status", "--porcelain"]);

    // 1. Unreferenced target SHA vs remote-tracking `main` base.
    let pack_vs_main = parent.path().join("pack-vs-main");
    let mut cmd_vs_main = Command::new(assert_cmd::cargo::cargo_bin!("prview"));
    cmd_vs_main
        .current_dir(&caller)
        .env("PRVIEW_HOME", parent.path().join("home"))
        .args([
            "--allow-project-execution",
            &unref_target.to_string(),
            "main",
            "--remote-only",
            "--no-fetch",
            "--no-cache",
            "--skip-security",
            "--no-zip",
            "--no-dashboard",
            "--profile",
            "generic",
            "--no-color",
            "--deadline",
            "30s",
            "--output-dir",
        ])
        .arg(&pack_vs_main);
    cmd_vs_main.assert().success();
    let patch_vs_main = fs::read_to_string(pack_vs_main.join("10_diff/full.patch")).unwrap();
    assert!(patch_vs_main.contains("+unreferenced target content"));
    assert!(patch_vs_main.contains("unref-only.txt"));

    // 2. Unreferenced target SHA vs unreferenced base SHA.
    let pack_vs_unref_base = parent.path().join("pack-vs-unref-base");
    let mut cmd_vs_unref = Command::new(assert_cmd::cargo::cargo_bin!("prview"));
    cmd_vs_unref
        .current_dir(&caller)
        .env("PRVIEW_HOME", parent.path().join("home"))
        .args([
            "--allow-project-execution",
            &unref_target.to_string(),
            &unref_base.to_string(),
            "--remote-only",
            "--no-fetch",
            "--no-cache",
            "--skip-security",
            "--no-zip",
            "--no-dashboard",
            "--profile",
            "generic",
            "--no-color",
            "--deadline",
            "30s",
            "--output-dir",
        ])
        .arg(&pack_vs_unref_base);
    cmd_vs_unref.assert().success();
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(pack_vs_unref_base.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["diff"]["stats"]["files_changed"], 2);
    let patch_vs_unref = fs::read_to_string(pack_vs_unref_base.join("10_diff/full.patch")).unwrap();
    assert!(patch_vs_unref.contains("-unreferenced base content"));
    assert!(patch_vs_unref.contains("+unreferenced target content"));

    assert!(
        !trap_marker.exists(),
        "--no-fetch must never contact origin"
    );
    assert_eq!(fs::read(caller.join(".git/HEAD")).unwrap(), head_before);
    assert_eq!(fs::read(caller.join(".git/index")).unwrap(), index_before);
    assert_eq!(fs::read(caller.join(".git/config")).unwrap(), config_before);
    assert_eq!(git(&caller, &["show-ref"]), refs_before);
    assert_eq!(git(&caller, &["status", "--porcelain"]), status_before);
}

#[test]
fn remote_only_no_fetch_rejects_missing_target_sha_without_network_fetch() {
    let parent = tempfile::tempdir().unwrap();
    let (caller, _foreign) = fixture(parent.path());
    let trap_marker = parent.path().join("origin-network-used");
    let trap_uploadpack = parent.path().join("trap-upload-pack");
    fs::write(
        &trap_uploadpack,
        format!(
            "#!/bin/sh\nprintf x >> '{}'\nexit 42\n",
            trap_marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&trap_uploadpack, fs::Permissions::from_mode(0o755)).unwrap();
    git(
        &caller,
        &[
            "remote",
            "add",
            "origin",
            &format!(
                "file://{}",
                parent.path().join("missing-upstream.git").display()
            ),
        ],
    );
    git(
        &caller,
        &[
            "config",
            "remote.origin.uploadpack",
            trap_uploadpack.to_str().unwrap(),
        ],
    );

    let missing_sha = "1111111111111111111111111111111111111111";
    let pack = parent.path().join("pack-missing");
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("prview"));
    cmd.current_dir(&caller)
        .env("PRVIEW_HOME", parent.path().join("home"))
        .args([
            "--allow-project-execution",
            missing_sha,
            "main",
            "--remote-only",
            "--no-fetch",
            "--no-cache",
            "--skip-security",
            "--no-zip",
            "--no-dashboard",
            "--profile",
            "generic",
            "--no-color",
            "--deadline",
            "30s",
            "--output-dir",
        ])
        .arg(&pack);
    let output = cmd.output().unwrap();
    assert!(!output.status.success(), "missing SHA must fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(missing_sha),
        "expected explicit error mentioning {missing_sha}, got: {stderr}"
    );
    assert!(!pack.exists(), "failed run must not publish a pack");
    assert!(
        !trap_marker.exists(),
        "--no-fetch must never contact origin"
    );
}

#[test]
fn remote_only_no_fetch_preserves_remote_ref_error_for_missing_hex_only_branch() {
    let parent = tempfile::tempdir().unwrap();
    let (caller, _foreign) = fixture(parent.path());
    let pack = parent.path().join("pack-hex-branch");
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("prview"));
    cmd.current_dir(&caller)
        .env("PRVIEW_HOME", parent.path().join("home"))
        .args([
            "--allow-project-execution",
            "topic",
            "deadbeef",
            "--remote-only",
            "--no-fetch",
            "--no-cache",
            "--skip-security",
            "--no-zip",
            "--no-dashboard",
            "--profile",
            "generic",
            "--no-color",
            "--deadline",
            "30s",
            "--output-dir",
        ])
        .arg(&pack);
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Could not resolve remote ref: origin/deadbeef"),
        "expected original remote ref resolution error on stderr, got: {stderr}"
    );
    assert!(
        !stderr.contains("ref 'deadbeef' does not point to a commit"),
        "hex-only branch name must not be misclassified as a full OID: {stderr}"
    );
    assert!(
        !stderr.contains("is not a full commit object id"),
        "hex-only branch name must not enter explicit OID resolution: {stderr}"
    );
}
