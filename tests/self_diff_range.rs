//! A target-tree check must not masquerade as review of an explicit self-diff.
mod support;

use prview::git::git_cmd;
use serde_json::Value;
use std::{fs, path::Path};
use tempfile::TempDir;

fn git(repo: &Path, args: &[&str]) {
    let output = git_cmd()
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn fixture() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init"]);
    git(repo, &["config", "user.name", "Range Test"]);
    git(repo, &["config", "user.email", "range@example.test"]);
    fs::write(repo.join("README.md"), "base\n").unwrap();
    fs::write(
        repo.join(".prview-policy.yml"),
        "version: 1\nmode: warn\ndefault_severity: ignore\n",
    )
    .unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "base"]);
    git(repo, &["branch", "-M", "main"]);
    git(repo, &["checkout", "-b", "feature"]);
    fs::write(repo.join("README.md"), "base\nchange\n").unwrap();
    git(repo, &["commit", "-am", "change"]);
    git(repo, &["branch", "self-alias"]);
    dir
}

fn run(
    env: &support::ContractEnvironment,
    repo: &Path,
    args: &[&str],
    code: i32,
) -> (Value, Value, Value) {
    let is_gate = args.first() == Some(&"gate");
    let mut command = if is_gate {
        env.bare_command()
    } else {
        env.command()
    };
    command.current_dir(repo).args(args);
    if is_gate {
        command.arg("--allow-project-execution");
    }
    let output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let cli: Value = serde_json::from_slice(&output.stdout).unwrap();
    let pack = Path::new(cli["output_dir"].as_str().unwrap());
    let read = |file: &str| -> Value {
        serde_json::from_slice(&fs::read(pack.join(file)).unwrap()).unwrap()
    };
    let gate = read("00_summary/MERGE_GATE.json");
    let report = read("report.json");
    let provenance = read("00_summary/PROVENANCE.json");
    assert_eq!(gate["review_range"], report["review_range"]);
    assert_eq!(gate["review_range"], provenance["review_range"]);
    assert_eq!(gate["decision"]["verdict"], report["gate"]["status"]);
    let metadata = fs::read_to_string(pack.join("00_summary/pr-metadata.txt")).unwrap();
    assert!(
        metadata.contains("HEAD: "),
        "empty comparisons still retain target identity"
    );
    let narrative = fs::read_to_string(pack.join("PR_REVIEW.md")).unwrap();
    if gate["review_range"]["comparisons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["status"] == "self_diff")
    {
        assert!(narrative.contains("No change reviewed"));
        assert!(
            gate["decision"]["review_caveats"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str().unwrap().contains("No change reviewed"))
        );
    }
    (cli, gate, provenance)
}

#[test]
fn explicit_self_diff_is_conditional_in_cli_and_all_pack_surfaces() {
    let repo = fixture();
    let env = support::ContractEnvironment::new();
    let (cli, gate, _) = run(
        &env,
        repo.path(),
        &[
            "HEAD",
            "self-alias",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
        ],
        0,
    );
    assert_eq!(cli["verdict"], "CONDITIONAL");
    assert_eq!(gate["decision"]["analysis_status"], "incomplete");
    assert_eq!(
        gate["decision"]["enforcement_disposition"],
        "review_required"
    );
    assert_eq!(
        gate["review_range"]["comparisons"][0]["status"],
        "self_diff"
    );
}

#[test]
fn gate_self_diff_strict_exit_uses_existing_review_required_contract() {
    let repo = fixture();
    for (args, code) in [
        (vec!["gate", "--base", "HEAD", "--json"], 0),
        (
            vec!["gate", "--base", "self-alias", "--strict", "--json"],
            2,
        ),
        (
            vec![
                "gate",
                "--base",
                "HEAD",
                "--exact-base",
                "--strict",
                "--json",
            ],
            2,
        ),
    ] {
        let env = support::ContractEnvironment::new();
        let (cli, gate, _) = run(&env, repo.path(), &args, code);
        assert_eq!(cli["verdict"], "CONDITIONAL");
        assert_eq!(gate["decision"]["allow_merge"], false);
        assert_eq!(
            gate["decision"]["enforcement_disposition"],
            "review_required"
        );
    }
}

#[test]
fn auto_self_current_only_and_distinct_equal_trees_are_not_explicit_self_diff() {
    let repo = fixture();
    git(repo.path(), &["checkout", "main"]);
    let env = support::ContractEnvironment::new();
    let (_, gate, _) = run(&env, repo.path(), &["gate", "--json", "--strict"], 0);
    assert_eq!(gate["decision"]["verdict"], "PASS");
    assert_eq!(gate["review_range"]["explicit_bases"], false);
    let env = support::ContractEnvironment::new();
    let (_, gate, _) = run(
        &env,
        repo.path(),
        &[
            "--current-only",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
        ],
        0,
    );
    assert_eq!(gate["review_range"]["current_only"], true);
    assert!(
        gate["review_range"]["comparisons"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(gate["decision"]["verdict"], "PASS");
    git(repo.path(), &["commit", "--allow-empty", "-m", "same tree"]);
    let env = support::ContractEnvironment::new();
    let (_, gate, _) = run(
        &env,
        repo.path(),
        &["gate", "--base", "HEAD^", "--strict", "--json"],
        0,
    );
    assert_eq!(
        gate["review_range"]["comparisons"][0]["status"],
        "equal_trees"
    );
    assert_eq!(gate["decision"]["verdict"], "PASS");
}

#[test]
fn mixed_ranges_keep_the_real_diff_and_name_the_unreviewed_range() {
    let repo = fixture();
    let env = support::ContractEnvironment::new();
    let (_, gate, prov) = run(
        &env,
        repo.path(),
        &[
            "HEAD",
            "self-alias",
            "main",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
        ],
        0,
    );
    assert_eq!(
        gate["review_range"]["comparisons"][0]["status"],
        "self_diff"
    );
    assert_eq!(gate["review_range"]["comparisons"][1]["status"], "compared");
    assert_eq!(prov["bases"].as_array().unwrap().len(), 2);
    assert_eq!(gate["decision"]["verdict"], "CONDITIONAL");
}

#[test]
fn descendant_base_names_effective_target_without_claiming_explicit_self_diff() {
    let repo = fixture();
    git(repo.path(), &["checkout", "-b", "descendant"]);
    fs::write(repo.path().join("README.md"), "base\nchange\nnext\n").unwrap();
    git(repo.path(), &["commit", "-am", "next"]);
    git(repo.path(), &["checkout", "feature"]);
    let env = support::ContractEnvironment::new();
    let (_, gate, prov) = run(
        &env,
        repo.path(),
        &["gate", "--base", "descendant", "--strict", "--json"],
        0,
    );
    let range = &gate["review_range"]["comparisons"][0];
    assert_eq!(range["status"], "merge_base_equals_target");
    assert_ne!(range["requested_base_sha"], range["target_sha"]);
    assert_eq!(range["effective_base_sha"], range["target_sha"]);
    assert_eq!(prov["base_sha"], range["target_sha"]);
    assert_eq!(gate["decision"]["verdict"], "PASS");
}

#[test]
fn update_cannot_reuse_auto_pass_for_explicit_self_diff() {
    let repo = fixture();
    git(repo.path(), &["checkout", "main"]);
    let env = support::ContractEnvironment::new();
    run(
        &env,
        repo.path(),
        &[
            "HEAD",
            "--update",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
        ],
        0,
    );
    let (cli, gate, _) = run(
        &env,
        repo.path(),
        &[
            "HEAD",
            "main",
            "--update",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
        ],
        0,
    );
    assert_eq!(cli["verdict"], "CONDITIONAL");
    assert_eq!(gate["review_range"]["explicit_bases"], true);
    let (_, gate, _) = run(
        &env,
        repo.path(),
        &[
            "HEAD",
            "--current-only",
            "--update",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
        ],
        0,
    );
    assert_eq!(gate["review_range"]["current_only"], true);
    assert_eq!(gate["decision"]["verdict"], "PASS");
    let (_, gate, _) = run(
        &env,
        repo.path(),
        &[
            "HEAD",
            "--update",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
        ],
        0,
    );
    assert_eq!(gate["review_range"]["current_only"], false);
    assert_eq!(gate["review_range"]["explicit_bases"], false);
    assert_eq!(gate["decision"]["verdict"], "PASS");
}

#[test]
fn self_diff_report_inside_the_caller_repo_uses_owned_output() {
    let repo = fixture();
    let env = support::ContractEnvironment::new();
    let output = repo.path().join("owned-review-pack");
    let (_, gate, _) = run(
        &env,
        repo.path(),
        &[
            "HEAD",
            "self-alias",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
            "--output-dir",
            output.to_str().unwrap(),
        ],
        0,
    );
    assert_eq!(gate["decision"]["verdict"], "CONDITIONAL");
    assert!(output.join("report.json").is_file());
    assert!(!output.join("00_summary/INCOMPLETE.json").exists());
}

#[test]
fn update_reuses_matching_explicit_self_and_mixed_assessments() {
    let repo = fixture();
    git(repo.path(), &["checkout", "main"]);
    let env = support::ContractEnvironment::new();
    for bases in [vec!["main"], vec!["main", "feature"]] {
        let mut args = vec!["HEAD"];
        args.extend(bases);
        args.extend([
            "--update",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
        ]);
        let (first, gate, _) = run(&env, repo.path(), &args, 0);
        assert_eq!(gate["decision"]["verdict"], "CONDITIONAL");
        let (repeated, repeated_gate, _) = run(&env, repo.path(), &args, 0);
        assert_eq!(first["output_dir"], repeated["output_dir"]);
        assert_eq!(gate, repeated_gate);
    }
}

#[test]
fn update_reuses_only_the_matching_pr_url_on_the_same_sha() {
    let repo = fixture();
    let env = support::ContractEnvironment::new();
    let review = |url: &str| {
        run(
            &env,
            repo.path(),
            &[
                "HEAD",
                "main",
                "--update",
                "--quick",
                "--skip-security",
                "--json",
                "--no-fetch",
                "--no-zip",
                "--pr-url",
                url,
            ],
            0,
        )
    };
    let first_url = "https://example.test/team/repo/pull/42";
    let (first, first_gate, _) = review(first_url);
    let (same, _, _) = review(&format!(" {first_url} "));
    assert_eq!(first["output_dir"], same["output_dir"]);

    let other_url = "https://example.test/team/repo/pull/43";
    let (changed, changed_gate, _) = review(other_url);
    assert_ne!(first["output_dir"], changed["output_dir"]);
    assert_eq!(first_gate["review_range"], changed_gate["review_range"]);
    let pack = Path::new(changed["output_dir"].as_str().unwrap());
    let report: Value =
        serde_json::from_slice(&fs::read(pack.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["meta"]["pr_display"], other_url);
    assert_eq!(report["meta"]["pr_status"], "provided_url");
    assert!(report["meta"]["pr"].is_null());
    let metadata = fs::read_to_string(pack.join("00_summary/pr-metadata.txt")).unwrap();
    assert!(metadata.contains(&format!("PR_URL: {other_url}")));
    let index = fs::read_to_string(pack.join("AI_INDEX.md")).unwrap();
    assert!(index.contains(&format!("PR: {other_url}")));
}

#[test]
fn update_regenerates_a_legacy_pr_and_risk_report_on_the_same_sha() {
    let repo = fixture();
    let env = support::ContractEnvironment::new();
    let args = [
        "HEAD",
        "main",
        "--update",
        "--quick",
        "--skip-security",
        "--json",
        "--no-fetch",
        "--no-zip",
    ];
    let (first, first_gate, _) = run(&env, repo.path(), &args, 0);
    let pack = Path::new(first["output_dir"].as_str().unwrap());
    let report_path = pack.join("report.json");
    let mut legacy: Value = serde_json::from_slice(&fs::read(&report_path).unwrap()).unwrap();
    let meta = legacy["meta"].as_object_mut().unwrap();
    meta.remove("pr_display");
    meta.remove("pr_status");
    let risk = legacy["quality"]["risk_heatmap"].as_object_mut().unwrap();
    risk.remove("summary");
    risk.remove("fully_assessed");
    risk.insert("risk_level".into(), Value::from("low"));
    fs::write(report_path, serde_json::to_vec(&legacy).unwrap()).unwrap();

    let (regenerated, new_gate, _) = run(&env, repo.path(), &args, 0);
    assert_ne!(first["output_dir"], regenerated["output_dir"]);
    assert_eq!(first_gate["review_range"], new_gate["review_range"]);
    let new_pack = Path::new(regenerated["output_dir"].as_str().unwrap());
    let report: Value =
        serde_json::from_slice(&fs::read(new_pack.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["meta"]["pr_display"], "not queried");
    assert_eq!(report["meta"]["pr_status"], "not_queried");
    let risk = &report["quality"]["risk_heatmap"];
    assert_eq!(risk["risk_level"], "not_fully_assessed");
    assert_eq!(risk["fully_assessed"], false);
    assert!(risk["summary"].as_str().is_some());
}

#[test]
fn update_rejects_a_pack_without_durable_publication() {
    let args = [
        "HEAD",
        "main",
        "--update",
        "--quick",
        "--skip-security",
        "--json",
        "--no-fetch",
        "--no-zip",
    ];
    for finalized in [false, true] {
        let repo = fixture();
        let env = support::ContractEnvironment::new();
        let (first, gate, _) = run(&env, repo.path(), &args, 0);
        let pack = Path::new(first["output_dir"].as_str().unwrap());
        let home = pack.ancestors().nth(4).unwrap();
        // Model a hard exit before the durable index commit. Both RUN and
        // report exist, even if the remaining finalization steps never ran.
        fs::write(home.join("index.jsonl"), "").unwrap();
        if !finalized {
            fs::remove_file(pack.join("00_summary/MANIFEST.json")).unwrap();
            fs::remove_file(pack.join("00_summary/SANITY.json")).unwrap();
        }
        let (regenerated, new_gate, _) = run(&env, repo.path(), &args, 0);
        assert_ne!(
            first["output_dir"], regenerated["output_dir"],
            "unpublished pack reused (finalized={finalized})"
        );
        assert_eq!(gate["review_range"], new_gate["review_range"]);
    }
}

#[test]
fn update_rejects_an_indexed_pack_without_valid_sanity() {
    let args = [
        "HEAD",
        "main",
        "--update",
        "--quick",
        "--skip-security",
        "--json",
        "--no-fetch",
        "--no-zip",
    ];
    for sanity_exists in [false, true] {
        let repo = fixture();
        let env = support::ContractEnvironment::new();
        let (first, _, _) = run(&env, repo.path(), &args, 0);
        let pack = Path::new(first["output_dir"].as_str().unwrap());
        let sanity = pack.join("00_summary/SANITY.json");
        if sanity_exists {
            let mut invalid: Value = serde_json::from_slice(&fs::read(&sanity).unwrap()).unwrap();
            invalid["valid"] = Value::Bool(false);
            fs::write(sanity, serde_json::to_vec(&invalid).unwrap()).unwrap();
        } else {
            fs::remove_file(sanity).unwrap();
        }
        let (regenerated, _, _) = run(&env, repo.path(), &args, 0);
        assert_ne!(
            first["output_dir"], regenerated["output_dir"],
            "indexed pack reused without valid SANITY (sanity_exists={sanity_exists})"
        );
    }
}

#[test]
fn update_reuses_durably_published_packs_without_zip_in_managed_paths() {
    let repo = fixture();
    let env = support::ContractEnvironment::new();
    let args = [
        "HEAD",
        "main",
        "--update",
        "--quick",
        "--skip-security",
        "--json",
        "--no-fetch",
        "--no-zip",
    ];
    let (first, _, _) = run(&env, repo.path(), &args, 0);
    let (unchanged, _, _) = run(&env, repo.path(), &args, 0);
    assert_eq!(first["output_dir"], unchanged["output_dir"]);
    let first_pack = Path::new(first["output_dir"].as_str().unwrap());
    assert!(!first_pack.join("artifacts.zip").exists());

    // A caller-selected name inside the managed branch directory is also a
    // legitimate published candidate and does not have to look timestamped.
    let custom = first_pack.parent().unwrap().join("zz-custom-pack");
    let (_, gate, _) = run(
        &env,
        repo.path(),
        &[
            "HEAD",
            "main",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
            "--output-dir",
            custom.to_str().unwrap(),
        ],
        0,
    );
    assert!(!custom.join("artifacts.zip").exists());
    let (unchanged, reused_gate, _) = run(&env, repo.path(), &args, 0);
    assert_eq!(unchanged["output_dir"], custom.to_str().unwrap());
    assert_eq!(gate, reused_gate);
}

#[test]
fn update_rejects_a_self_pack_with_a_conflicting_canonical_pass() {
    let repo = fixture();
    git(repo.path(), &["checkout", "main"]);
    let env = support::ContractEnvironment::new();
    let args = [
        "HEAD",
        "main",
        "--update",
        "--quick",
        "--skip-security",
        "--json",
        "--no-fetch",
        "--no-zip",
    ];
    let (first, mut gate, _) = run(&env, repo.path(), &args, 0);
    gate["decision"]["verdict"] = Value::from("PASS");
    gate["decision"]["allow_merge"] = Value::from(true);
    gate["decision"]["analysis_status"] = Value::from("complete");
    gate["decision"]["enforcement_disposition"] = Value::from("clean");
    gate["decision"]["merge_recommendation"] = Value::from("approve");
    gate["decision"]["review_caveats"] = serde_json::json!([]);
    let gate_path =
        Path::new(first["output_dir"].as_str().unwrap()).join("00_summary/MERGE_GATE.json");
    fs::write(gate_path, serde_json::to_vec(&gate).unwrap()).unwrap();
    let output = env
        .command()
        .current_dir(repo.path())
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let repeated: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        repeated["verdict"],
        "CONDITIONAL",
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_ne!(first["output_dir"], repeated["output_dir"]);
    let regenerated: Value = serde_json::from_slice(
        &fs::read(
            Path::new(repeated["output_dir"].as_str().unwrap()).join("00_summary/MERGE_GATE.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(regenerated["decision"]["allow_merge"], false);
}

#[test]
fn update_compares_effective_base_without_disabling_identical_range_reuse() {
    let repo = fixture();
    git(repo.path(), &["checkout", "-b", "other", "main"]);
    fs::write(repo.path().join("README.md"), "base\nchange\n").unwrap();
    git(
        repo.path(),
        &["commit", "-am", "same tree on divergent base"],
    );
    git(repo.path(), &["checkout", "feature"]);
    let env = support::ContractEnvironment::new();
    let (exact, exact_gate, _) = run(
        &env,
        repo.path(),
        &["gate", "--base", "other", "--exact-base", "--json"],
        0,
    );
    let exact_range = &exact_gate["review_range"]["comparisons"][0];
    assert_eq!(exact_range["status"], "equal_trees");
    assert_ne!(exact_range["requested_base_sha"], exact_range["target_sha"]);
    let args = [
        "feature",
        "other",
        "--update",
        "--quick",
        "--skip-security",
        "--json",
        "--no-fetch",
        "--no-zip",
    ];
    let (normalized, normalized_gate, _) = run(&env, repo.path(), &args, 0);
    assert_ne!(
        normalized["output_dir"], exact["output_dir"],
        "an unchanged requested tip cannot reuse a different effective comparison"
    );
    let normalized_range = &normalized_gate["review_range"]["comparisons"][0];
    assert_eq!(normalized_range["status"], "compared");
    assert_eq!(
        normalized_range["requested_base_sha"],
        exact_range["requested_base_sha"]
    );
    assert_ne!(
        normalized_range["effective_base_sha"],
        exact_range["effective_base_sha"]
    );
    // Keep only the current seed eligible, independent of timestamp ordering.
    fs::remove_dir_all(Path::new(exact["output_dir"].as_str().unwrap())).unwrap();
    let (unchanged, _, _) = run(&env, repo.path(), &args, 0);
    assert_eq!(unchanged["output_dir"], normalized["output_dir"]);

    // Exact and normalized modes may still reuse when the effective range agrees.
    let env = support::ContractEnvironment::new();
    let (ancestor_exact, _, _) = run(
        &env,
        repo.path(),
        &["gate", "--base", "main", "--exact-base", "--json"],
        0,
    );
    let (ancestor_normalized, _, _) = run(
        &env,
        repo.path(),
        &[
            "feature",
            "main",
            "--update",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
        ],
        0,
    );
    assert_eq!(
        ancestor_normalized["output_dir"],
        ancestor_exact["output_dir"]
    );
}

#[test]
fn mcp_automatic_base_transport_keeps_automatic_self_diff_semantics() {
    let repo = fixture();
    git(repo.path(), &["checkout", "main"]);
    let env = support::ContractEnvironment::new();
    let (_, gate, _) = run(
        &env,
        repo.path(),
        &[
            "--auto-selected-bases",
            "HEAD",
            "main",
            "--quick",
            "--skip-security",
            "--json",
            "--no-fetch",
            "--no-zip",
        ],
        0,
    );
    assert_eq!(gate["review_range"]["explicit_bases"], false);
    assert_eq!(gate["decision"]["verdict"], "PASS");
}

#[test]
fn real_change_and_human_cli_preserve_the_review_boundary() {
    let repo = fixture();
    let env = support::ContractEnvironment::new();
    let (_, gate, _) = run(
        &env,
        repo.path(),
        &["gate", "--base", "main", "--strict", "--json"],
        0,
    );
    assert_eq!(gate["decision"]["verdict"], "PASS");
    assert_eq!(gate["review_range"]["comparisons"][0]["status"], "compared");
    let env = support::ContractEnvironment::new();
    let output = env
        .command()
        .current_dir(repo.path())
        .args([
            "HEAD",
            "self-alias",
            "--quick",
            "--skip-security",
            "--no-fetch",
            "--no-zip",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("CONDITIONAL"), "{stdout}");
    assert!(stdout.contains("No change reviewed"), "{stdout}");
}

#[test]
fn self_diff_does_not_soften_an_existing_block() {
    let repo = fixture();
    fs::write(
        repo.path().join(".prview-policy.yml"),
        "version: 1\nmode: block\ndefault_severity: block\n",
    )
    .unwrap();
    git(repo.path(), &["commit", "-am", "block unavailable checks"]);
    let env = support::ContractEnvironment::new();
    fs::write(env.scanner_path(), "#!/bin/sh\nexit 1\n").unwrap();
    let (_, gate, _) = run(
        &env,
        repo.path(),
        &["gate", "--base", "HEAD", "--strict", "--json"],
        1,
    );
    assert_eq!(gate["decision"]["verdict"], "BLOCK");
    assert_eq!(gate["decision"]["enforcement_disposition"], "block");
}
