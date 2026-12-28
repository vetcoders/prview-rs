use super::*;

fn generate_fixture_pack(
    repo_root: &Path,
    output_dir: &Path,
    target_sha: &str,
    base_sha: &str,
    governor: &crate::governor::ResourceGovernor,
) -> Result<PathBuf> {
    let ledger = crate::ledger::TaskLedger::new();
    generate_fixture_pack_with_ledger(
        repo_root, output_dir, target_sha, base_sha, governor, &ledger,
    )
}

fn generate_fixture_pack_with_ledger(
    repo_root: &Path,
    output_dir: &Path,
    target_sha: &str,
    base_sha: &str,
    governor: &crate::governor::ResourceGovernor,
    ledger: &crate::ledger::TaskLedger,
) -> Result<PathBuf> {
    generate_fixture_pack_with_ledger_and_diffs(
        repo_root,
        output_dir,
        target_sha,
        base_sha,
        governor,
        ledger,
        FixturePackOptions::default(),
    )
}

/// Rarely-varied, review-shaped inputs to [`generate_fixture_pack_with_ledger_and_diffs`],
/// grouped so the function stays under clippy's `too_many_arguments` threshold.
#[derive(Default)]
struct FixturePackOptions<'a> {
    diffs: &'a [Diff],
    worktree_head: FixtureWorktreeHead<'a>,
    /// Executed checks the pack must judge. Empty is the historical shape: a
    /// pack whose verdict rests on structure alone.
    checks: &'a [CheckResult],
    /// The operator worktree's dirty paths, frozen before the checks (R4-19).
    /// `Some(empty)` — a clean tree — is the default so existing fixtures keep
    /// their meaning.
    worktree_dirty_paths: Option<std::collections::BTreeSet<String>>,
    /// `None` keeps the builder's default (`warn`). A fixture that needs a
    /// failing check to actually hold the merge says so here.
    policy_mode: Option<crate::policy::PolicyMode>,
}

/// What a fixture pack captured about the operator checkout. The default is the
/// local-review shape — the operator checkout IS the reviewed target — because a
/// pack that can neither name its checkout nor show a materialised reviewed tree
/// is refused at publication.
#[derive(Default, Clone, Copy)]
enum FixtureWorktreeHead<'a> {
    #[default]
    IsTarget,
    Sha(&'a str),
    Unknown,
}

fn generate_fixture_pack_with_ledger_and_diffs(
    repo_root: &Path,
    output_dir: &Path,
    target_sha: &str,
    base_sha: &str,
    governor: &crate::governor::ResourceGovernor,
    ledger: &crate::ledger::TaskLedger,
    options: FixturePackOptions<'_>,
) -> Result<PathBuf> {
    let mut config = test_config_builder()
        .repo_root(repo_root)
        .target(Some("feature"))
        .bases(&["main"])
        .profile(test_generic_profile())
        .execution_mode(ExecutionMode::Standard)
        .run_tests(false)
        .run_lint(false)
        .do_fetch(false)
        .use_cache(false)
        .create_zip(true)
        .build();
    config.run_bundle = false;
    config.run_security = false;
    config.run_heuristics = false;
    config.create_dashboard = true;
    config.quiet = true;
    config.output_dir = Some(output_dir.to_path_buf());
    if let Some(mode) = options.policy_mode {
        config.policy.mode = mode;
    }
    let fixture_dirty_paths = options.worktree_dirty_paths.clone().unwrap_or_default();

    let resolved_target = ResolvedRef {
        name: "feature".to_string(),
        commit_id: target_sha.to_string(),
        is_remote: false,
    };
    let resolved_bases = [ResolvedRef {
        name: "main".to_string(),
        commit_id: base_sha.to_string(),
        is_remote: false,
    }];

    generate(GenerateInput {
        config: &config,
        ledger,
        scope: None,
        diffs: options.diffs,
        checks: options.checks,
        heuristics: None,
        resolved_target: &resolved_target,
        resolved_bases: &resolved_bases,
        run_start: Instant::now(),
        skipped_checks: Vec::new(),
        // One status read, two derived facts — exactly as
        // `capture_worktree_provenance` produces them. Deriving cleanliness
        // from the path set keeps a fixture from claiming a clean tree beside a
        // list of dirty files.
        worktree_clean: Some(fixture_dirty_paths.is_empty()),
        worktree_status_digest: None,
        worktree_dirty_paths: Some(fixture_dirty_paths),
        worktree_head_sha: match options.worktree_head {
            FixtureWorktreeHead::IsTarget => Some(target_sha.to_owned()),
            FixtureWorktreeHead::Sha(sha) => Some(sha.to_owned()),
            FixtureWorktreeHead::Unknown => None,
        },
        governor,
    })
}

fn assert_no_success_surfaces(output_dir: &Path, seam: ArtifactGenerationSeam) {
    for relative in CANCELLED_GENERATION_SUCCESS_SURFACES {
        let path = output_dir.join(relative);
        assert!(
            !path.exists(),
            "{} survived cancellation at {}",
            path.display(),
            seam.label()
        );
    }
}

#[test]
fn review80_deleted_cargo_manifest_keeps_base_rust_api_in_scope() {
    let repo = tempfile::tempdir().unwrap();
    run_git_fixture(repo.path(), &["init", "-q", "-b", "main"]);
    write_commit_fixture(
        repo.path(),
        "Cargo.toml",
        "[package]\nname=\"manifest_scope\"\nversion=\"0.1.0\"\nedition=\"2021\"\n[lib]\npath=\"own.rs\"\n",
    );
    let base = write_commit_fixture(repo.path(), "own.rs", "pub fn still_present() {}\n");
    run_git_fixture(repo.path(), &["rm", "--", "Cargo.toml"]);
    run_git_fixture(
        repo.path(),
        &[
            "-c",
            "user.name=prview test",
            "-c",
            "user.email=prview@example.test",
            "commit",
            "-qm",
            "remove manifest",
        ],
    );
    let git_repo = Repository::open(repo.path()).unwrap();
    let target = ResolvedRef {
        name: "HEAD".into(),
        commit_id: git2::Repository::open(repo.path())
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id()
            .to_string(),
        is_remote: false,
    };
    let base_ref = ResolvedRef {
        name: "base".into(),
        commit_id: base.clone(),
        is_remote: false,
    };
    let diffs = git_repo.generate_diffs(&target, &[base_ref], true).unwrap();
    let native = git_cmd()
        .current_dir(repo.path())
        .args(["diff", "--name-status", &base, &target.commit_id])
        .output()
        .unwrap();
    assert!(native.status.success());
    assert_eq!(String::from_utf8(native.stdout).unwrap(), "D\tCargo.toml\n");
    assert_eq!(diffs[0].files.len(), 1);
    assert_eq!(diffs[0].files[0].path, "Cargo.toml");
    let output = tempfile::tempdir().unwrap();
    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let pack = generate_fixture_pack_with_ledger_and_diffs(
        repo.path(),
        &output.path().join("pack"),
        &target.commit_id,
        &base,
        &crate::governor::ResourceGovernor::new(),
        &TaskLedger::new(),
        FixturePackOptions {
            diffs: &diffs,
            ..Default::default()
        },
    )
    .unwrap();
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(pack.join("report.json")).unwrap()).unwrap();
    let api = &report["quality"]["breaking_changes"];
    assert_ne!(
        api["rust_status"], "NOT_APPLICABLE",
        "base Rust scope was discarded: {api}"
    );
    assert!(
        api["rust_api_delta"].is_object(),
        "base Rust scope requires API evidence: {api}"
    );
    if api["status"] == "UNKNOWN" {
        assert_eq!(api["analysis_complete"], false);
    }
}

#[test]
fn snapshot_final_observation_keeps_creation_target_after_branch_moves() {
    let (repo, base, target) = init_advanced_base_fixture();
    let snapshot = crate::git::create_worktree_snapshot(repo.path(), &target).unwrap();
    let ledger = TaskLedger::new();
    ledger.set_shared_snapshot(Some(snapshot));
    run_git_fixture(repo.path(), &["update-ref", "refs/heads/feature", &base]);
    ledger.observe_snapshot("after-check", Some("fixture"));
    let final_observation = ledger.current_snapshot_observation().unwrap();
    assert_eq!(final_observation.expected_target_sha, target);
    assert_eq!(
        final_observation.observed_head_sha.as_deref(),
        Some(target.as_str())
    );
    assert!(!final_observation.requires_review());
    assert!(ledger.snapshot_observations().is_empty());
}

#[test]
fn snapshot_target_mismatch_aborts_before_pack_publication() {
    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base, target) = init_advanced_base_fixture();
    let snapshot = crate::git::create_worktree_snapshot(repo.path(), &target).unwrap();
    let ledger = TaskLedger::new();
    ledger.set_shared_snapshot(Some(snapshot));
    let output = publication_home.path().join("mismatched-pack");
    let governor = crate::governor::ResourceGovernor::new();
    let error =
        generate_fixture_pack_with_ledger(repo.path(), &output, &base, &base, &governor, &ledger)
            .expect_err("a snapshot of another target must not be published");
    let message = format!("{error:#}");
    assert!(
        message.contains("shared snapshot target mismatch"),
        "{message}"
    );
    assert!(
        message.contains(&base) && message.contains(&target),
        "{message}"
    );
    assert!(
        !output.exists(),
        "mismatched identities must fail before output allocation"
    );
}

/// An empty ledger is not evidence of a clean review: if the reviewed target is
/// not the operator's own checkout, the dispatcher owed this run a materialised
/// tree. Publishing anyway would describe the target with the operator's files.
#[test]
fn off_head_review_without_a_shared_snapshot_aborts_before_pack_publication() {
    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base, target) = init_advanced_base_fixture();
    let governor = crate::governor::ResourceGovernor::new();
    let unverified = publication_home.path().join("unverified-pack");
    let error = generate_fixture_pack_with_ledger_and_diffs(
        repo.path(),
        &unverified,
        &target,
        &base,
        &governor,
        &TaskLedger::new(),
        FixturePackOptions {
            worktree_head: FixtureWorktreeHead::Sha(&base),
            ..Default::default()
        },
    )
    .expect_err("an unmaterialised reviewed tree must not be published");
    let message = format!("{error:#}");
    assert!(
        message.contains("shared snapshot missing for an off-HEAD review"),
        "{message}"
    );
    assert!(
        message.contains(&target) && message.contains(&base),
        "{message}"
    );
    assert!(
        !unverified.exists(),
        "an unobserved reviewed tree must fail before output allocation"
    );

    // An unknown operator checkout is not permission either. `--quick`/`--watch`
    // publish with an empty ledger, and a HEAD that moved during capture leaves
    // the identity unknown by design; unknown must fail the same way a mismatch
    // does, never fall through to the local files.
    let unknown = publication_home.path().join("unknown-head-pack");
    let error = generate_fixture_pack_with_ledger_and_diffs(
        repo.path(),
        &unknown,
        &target,
        &base,
        &governor,
        &TaskLedger::new(),
        FixturePackOptions {
            worktree_head: FixtureWorktreeHead::Unknown,
            ..Default::default()
        },
    )
    .expect_err("an unknown operator checkout must not be published");
    let message = format!("{error:#}");
    assert!(
        message.contains("shared snapshot missing for a review with an unknown operator checkout"),
        "{message}"
    );
    assert!(message.contains(&target), "{message}");
    assert!(
        !unknown.exists(),
        "an unknown operator checkout must fail before output allocation"
    );

    // The local review keeps its snapshot-free path: the repo root IS the target.
    let local = publication_home.path().join("local-pack");
    generate_fixture_pack_with_ledger_and_diffs(
        repo.path(),
        &local,
        &target,
        &base,
        &governor,
        &TaskLedger::new(),
        FixturePackOptions {
            worktree_head: FixtureWorktreeHead::Sha(&target),
            ..Default::default()
        },
    )
    .expect("a review of the operator checkout needs no snapshot");
}

#[test]
fn snapshot_tracked_changes_are_preserved_as_review_evidence() {
    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base, target) = init_advanced_base_fixture();
    let snapshot = crate::git::create_worktree_snapshot(repo.path(), &target).unwrap();
    fs::write(
        snapshot.worktree_path.join("own.rs"),
        "pub fn own() -> u8 { 9 }\n",
    )
    .unwrap();
    let ledger = crate::ledger::TaskLedger::new();
    ledger.set_shared_snapshot(Some(snapshot));
    let output = tempfile::tempdir().unwrap();
    let pack = output.path().join("pack");
    let governor = crate::governor::ResourceGovernor::new();
    generate_fixture_pack_with_ledger(repo.path(), &pack, &target, &base, &governor, &ledger)
        .unwrap();

    let evidence = pack.join("20_quality/SNAPSHOT_INTEGRITY.json");
    assert!(
        evidence.is_file(),
        "tracked changes in the shared snapshot need durable evidence"
    );
    let evidence: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(evidence).unwrap()).unwrap();
    assert_eq!(evidence["expected_target_sha"], target);
    assert_eq!(evidence["status"], "modified");
    assert_eq!(evidence["changed_paths"][0], "own.rs");
    let gate: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/MERGE_GATE.json")).unwrap())
            .unwrap();
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("report.json")).unwrap()).unwrap();
    for caveats in [
        &gate["decision"]["review_caveats"],
        &report["gate"]["review_caveats"],
    ] {
        assert!(caveats.as_array().unwrap().iter().any(|c| {
            c.as_str()
                .is_some_and(|s| s.contains("Snapshot integrity") && s.contains("own.rs"))
        }));
    }
}

/// A cancelled pack must not be advertised as the latest completed review
/// (parent `latest` symlink) or as a row in the run index. Publication is
/// irreversible; the seam check has to run before those side effects.
fn assert_cancelled_pack_is_not_published(output_dir: &Path, seam: ArtifactGenerationSeam) {
    if let Some(parent) = output_dir.parent() {
        let latest = parent.join("latest");
        if latest.exists() {
            let target = fs::read_link(&latest).unwrap_or_default();
            assert_ne!(
                target.as_os_str(),
                output_dir.file_name().unwrap_or_default(),
                "cancelled pack at {} was published as latest ({})",
                seam.label(),
                latest.display()
            );
        }
    }

    let index = crate::config::prview_home().join("index.jsonl");
    if index.exists() {
        let hay = fs::read_to_string(&index).unwrap_or_default();
        let path = output_dir.display().to_string();
        assert!(
            !hay.contains(&path),
            "cancelled pack at {} was registered in the run index: {path}",
            seam.label()
        );
    }
}

#[test]
fn cancellation_injection_stops_every_artifact_generation_seam() {
    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    assert_eq!(ArtifactGenerationSeam::ALL.len(), 23);
    let unique_labels: std::collections::HashSet<_> = ArtifactGenerationSeam::ALL
        .iter()
        .map(|seam| seam.label())
        .collect();
    assert_eq!(unique_labels.len(), ArtifactGenerationSeam::ALL.len());

    let (repo, base_sha, target_sha) = init_advanced_base_fixture();
    for (index, seam) in ArtifactGenerationSeam::ALL.iter().copied().enumerate() {
        let output = tempfile::tempdir().expect("output tempdir");
        let output_dir = output.path().join("pack");
        let governor = crate::governor::ResourceGovernor::new();
        let probe = generation_seam_test_hook::ProbeGuard::install(Some(seam));

        let error =
            generate_fixture_pack(repo.path(), &output_dir, &target_sha, &base_sha, &governor)
                .expect_err("injected cancellation must stop artifact generation");
        let observed = probe.observed();
        drop(probe);

        assert!(
            crate::governor::is_cancellation(&error),
            "{} returned {error:#}",
            seam.label()
        );
        assert_eq!(
            observed,
            ArtifactGenerationSeam::ALL[..=index],
            "generation did not stop exactly at {}",
            seam.label()
        );
        if let Some(next) = ArtifactGenerationSeam::ALL.get(index + 1) {
            assert!(
                !observed.contains(next),
                "stage after {} was observed: {}",
                seam.label(),
                next.label()
            );
        }

        assert_no_success_surfaces(&output_dir, seam);
        assert_cancelled_pack_is_not_published(&output_dir, seam);
        let incomplete: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(output_dir.join("00_summary/INCOMPLETE.json"))
                .expect("incomplete marker"),
        )
        .expect("valid incomplete JSON");
        assert_eq!(incomplete["status"], "incomplete");
        assert_eq!(incomplete["reason"], "cancelled");
        assert_eq!(incomplete["stage"], seam.label());
        assert!(
            incomplete.get("artifacts_root").is_none(),
            "an operator's --output-dir is never named for retention"
        );
    }
}

/// A pack prview owns under its runs root (allocated, or MCP-reserved) and
/// cancelled during generation names itself, so retention can manage it;
/// a caller-drift pack never does.
#[test]
fn a_cancelled_managed_pack_names_itself_for_retention() {
    let root = tempfile::tempdir().expect("root");
    let managed = root.path().join("managed");
    fs::create_dir(&managed).unwrap();
    mark_generation_cancelled(&managed, true, ArtifactGenerationSeam::MergeGate, None)
        .expect("marker");
    let marker: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(managed.join("00_summary/INCOMPLETE.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(marker["artifacts_root"], managed.display().to_string());

    let explicit = root.path().join("explicit");
    fs::create_dir(&explicit).unwrap();
    mark_generation_cancelled(&explicit, false, ArtifactGenerationSeam::MergeGate, None)
        .expect("marker");
    let marker: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(explicit.join("00_summary/INCOMPLETE.json")).unwrap(),
    )
    .unwrap();
    assert!(marker.get("artifacts_root").is_none());
}

/// A deadline reaching artifact generation produces the same typed
/// incompleteness as an operator's Ctrl-C — and names itself, because "the
/// operator stopped this" and "prview ran out of time" send the reader looking
/// in two different places.
#[test]
fn a_deadline_during_generation_names_itself_in_the_incomplete_marker() {
    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base_sha, target_sha) = init_advanced_base_fixture();
    let output = tempfile::tempdir().expect("output tempdir");
    let output_dir = output.path().join("pack");
    let governor = crate::governor::ResourceGovernor::new();
    let budget = Duration::from_secs(1800);
    let seam = ArtifactGenerationSeam::MergeGate;
    let probe = generation_seam_test_hook::ProbeGuard::install_with_reason(
        Some(seam),
        crate::governor::CancelReason::Deadline { budget },
    );

    let error = generate_fixture_pack(repo.path(), &output_dir, &target_sha, &base_sha, &governor)
        .expect_err("an expired run must stop artifact generation");
    drop(probe);

    assert!(crate::governor::is_cancellation(&error), "{error:#}");
    assert_eq!(
        crate::governor::deadline_exceeded(&error),
        Some(budget),
        "the artifact stage must return the run's own typed deadline: {error:#}"
    );
    assert_no_success_surfaces(&output_dir, seam);
    assert_cancelled_pack_is_not_published(&output_dir, seam);

    let incomplete: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output_dir.join("00_summary/INCOMPLETE.json"))
            .expect("incomplete marker"),
    )
    .expect("valid incomplete JSON");
    assert_eq!(incomplete["schema_version"], "1.0");
    assert_eq!(incomplete["status"], "incomplete");
    assert_eq!(incomplete["reason"], "deadline exceeded");
    assert_eq!(incomplete["deadline_secs"], 1800);
    assert_eq!(incomplete["stage"], seam.label());
}

#[test]
fn cancellation_at_publication_preserves_existing_latest() {
    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base_sha, target_sha) = init_advanced_base_fixture();
    let output = tempfile::tempdir().expect("output tempdir");
    let first = output.path().join("first");
    let governor = crate::governor::ResourceGovernor::new();
    generate_fixture_pack(repo.path(), &first, &target_sha, &base_sha, &governor)
        .expect("completed predecessor pack");

    #[cfg(unix)]
    {
        let latest = output.path().join("latest");
        assert_eq!(
            fs::read_link(&latest).expect("predecessor latest"),
            first.file_name().expect("first basename")
        );
    }

    let second = output.path().join("second");
    let cancel_governor = crate::governor::ResourceGovernor::new();
    let probe = generation_seam_test_hook::ProbeGuard::install(Some(
        ArtifactGenerationSeam::RunIndexPublication,
    ));
    generate_fixture_pack(
        repo.path(),
        &second,
        &target_sha,
        &base_sha,
        &cancel_governor,
    )
    .expect_err("publication seam must stop before advertising the new pack");
    drop(probe);

    #[cfg(unix)]
    {
        let latest = output.path().join("latest");
        assert_eq!(
            fs::read_link(&latest).expect("preserved latest"),
            first.file_name().expect("first basename"),
            "cancel must not retarget latest at the incomplete pack"
        );
    }
    assert_cancelled_pack_is_not_published(&second, ArtifactGenerationSeam::RunIndexPublication);
}

#[test]
fn explicit_output_dir_is_one_immutable_pack_path() {
    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base_sha, target_sha) = init_advanced_base_fixture();
    let output = tempfile::tempdir().expect("output tempdir");
    let pack = output.path().join("pack");
    let governor = crate::governor::ResourceGovernor::new();

    generate_fixture_pack(repo.path(), &pack, &target_sha, &base_sha, &governor)
        .expect("first explicit pack claims the path");
    let first_identity = fs::read_to_string(pack.join("00_summary/RUN.json")).unwrap();
    let error = generate_fixture_pack(repo.path(), &pack, &target_sha, &base_sha, &governor)
        .expect_err("a second run cannot overwrite one historical pack path");

    assert!(
        error.to_string().contains("must name a new directory"),
        "got {error:#}"
    );
    assert_eq!(
        fs::read_to_string(pack.join("00_summary/RUN.json")).unwrap(),
        first_identity,
        "the rejected rerun must not mix stale and new artifact files"
    );
    assert_eq!(
        crate::storage::RunIndex::load().entries().len(),
        1,
        "one immutable output path owns one history row"
    );
}

#[test]
fn index_commit_failure_is_fatal_and_does_not_publish_a_completed_run() {
    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base_sha, target_sha) = init_advanced_base_fixture();
    let output = tempfile::tempdir().expect("output tempdir");
    let pack = output.path().join("pack");
    let governor = crate::governor::ResourceGovernor::new();
    crate::storage::arm_test_index_save_failure();

    let error = generate_fixture_pack(repo.path(), &pack, &target_sha, &base_sha, &governor)
        .expect_err("an unindexed pack must not be reported as completed");

    assert!(
        error.to_string().contains("run publication failed"),
        "got {error:#}"
    );
    assert!(
        crate::storage::RunIndex::load().entries().is_empty(),
        "failed publication must not manufacture an index row"
    );
    #[cfg(unix)]
    assert!(
        !output.path().join("latest").exists(),
        "failed publication must roll back its latest advertisement"
    );
}

/// Use the name of a live, exclusively allocated test directory as the
/// reservation identity. No fixture label contributes to its value.
fn reservation_fixture_id(owner: &tempfile::TempDir) -> String {
    owner
        .path()
        .file_name()
        .expect("temporary directory name")
        .to_string_lossy()
        .into_owned()
}

/// The early refusal applies the claim's rule without claiming anything: a new
/// path passes and is not created, a filled directory fails with the claim's
/// own message, and an MCP reservation passes without being consumed.
#[test]
fn an_explicit_output_dir_is_validated_without_being_claimed() {
    let tmp = tempfile::tempdir().expect("output root");
    let fresh = tmp.path().join("fresh");
    validate_explicit_output_dir_with_reservation(&fresh, None).expect("a new path is fine");
    assert!(!fresh.exists(), "validation creates nothing");

    let filled = tmp.path().join("filled");
    fs::create_dir_all(filled.join("00_summary")).unwrap();
    fs::write(filled.join("00_summary/INCOMPLETE.json"), "{}").unwrap();
    let error = validate_explicit_output_dir_with_reservation(&filled, None)
        .expect_err("a directory an earlier run filled can never be claimed");
    assert!(
        error
            .to_string()
            .contains("--output-dir must name a new directory for one immutable pack"),
        "{error:#}"
    );

    let reserved = tmp.path().join("reserved");
    fs::create_dir(&reserved).unwrap();
    let nonce = reservation_fixture_id(&tmp);
    reserve_mcp_output_dir(&reserved, &nonce).unwrap();
    fs::write(reserved.join("run.log"), "launcher output").unwrap();
    validate_explicit_output_dir_with_reservation(&reserved, Some(&nonce))
        .expect("MCP's reserved directory stays usable");
    assert!(
        reserved.join(MCP_OUTPUT_RESERVATION_FILE).exists(),
        "validation does not consume the reservation"
    );
    claim_explicit_output_dir_with_reservation(&reserved, Some(&nonce))
        .expect("the claim still succeeds afterwards");
}

#[test]
fn mcp_output_reservation_is_strict_and_single_use() {
    let tmp = tempfile::tempdir().expect("output root");
    let pack = tmp.path().join("pack");
    fs::create_dir(&pack).expect("exclusive MCP allocation");
    let nonce = reservation_fixture_id(&tmp);
    reserve_mcp_output_dir(&pack, &nonce).expect("reservation");
    fs::write(pack.join("run.log"), "launcher output").expect("allowed log");
    fs::write(pack.join("run.stderr.log"), "").expect("allowed stderr");

    assert_eq!(
        claim_explicit_output_dir_with_reservation(&pack, Some(&nonce))
            .expect("matching reservation claims the fresh directory"),
        ClaimedOutputDir::McpReservation,
        "a consumed MCP reservation is prview's own directory"
    );
    assert_eq!(
        claim_explicit_output_dir_with_reservation(&tmp.path().join("operator"), None)
            .expect("a new operator directory"),
        ClaimedOutputDir::Created,
        "an operator's --output-dir is never prview's to manage"
    );
    assert!(
        !pack.join(MCP_OUTPUT_RESERVATION_FILE).exists(),
        "the one-shot reservation is consumed"
    );
    claim_explicit_output_dir_with_reservation(&pack, Some(&nonce))
        .expect_err("the same reserved path cannot be claimed twice");

    let wrong_nonce = tmp.path().join("wrong-nonce");
    fs::create_dir(&wrong_nonce).unwrap();
    let owner = tempfile::tempdir().expect("second reservation owner");
    let other = reservation_fixture_id(&owner);
    assert_ne!(nonce, other);
    reserve_mcp_output_dir(&wrong_nonce, &other).unwrap();
    claim_explicit_output_dir_with_reservation(&wrong_nonce, Some(&nonce))
        .expect_err("a wrong nonce cannot adopt the directory");
    assert!(
        wrong_nonce.join(MCP_OUTPUT_RESERVATION_FILE).exists(),
        "a failed claim does not consume the real reservation"
    );
    claim_explicit_output_dir_with_reservation(&wrong_nonce, Some(&other))
        .expect("the original owner can claim after the mismatch");

    let contaminated = tmp.path().join("contaminated");
    fs::create_dir(&contaminated).unwrap();
    reserve_mcp_output_dir(&contaminated, &nonce).unwrap();
    fs::write(contaminated.join("stale-artifact.json"), "{}").unwrap();
    claim_explicit_output_dir_with_reservation(&contaminated, Some(&nonce))
        .expect_err("unexpected content prevents stale-pack adoption");

    let missing = tmp.path().join("missing");
    fs::create_dir(&missing).unwrap();
    claim_explicit_output_dir_with_reservation(&missing, Some(&nonce))
        .expect_err("a nonce without its create-new sentinel proves nothing");
}

#[test]
fn cancellation_while_waiting_for_publication_lock_finalizes_the_pack_as_incomplete() {
    use std::sync::Arc;
    use std::time::Duration;

    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base_sha, target_sha) = init_advanced_base_fixture();
    let output = tempfile::tempdir().expect("output tempdir");
    let first = output.path().join("first");
    let first_governor = crate::governor::ResourceGovernor::new();
    generate_fixture_pack(repo.path(), &first, &target_sha, &base_sha, &first_governor)
        .expect("completed predecessor pack");

    let held_publication = crate::storage::acquire_publication_lock(|| false).unwrap();
    let governor = Arc::new(crate::governor::ResourceGovernor::new());
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let _waiting = crate::storage::PublicationLockWaitGuard::install(waiting_tx);
    let canceller = {
        let governor = Arc::clone(&governor);
        std::thread::spawn(move || {
            waiting_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("run never reached the busy publication lock");
            governor.cancel();
        })
    };
    let second = output.path().join("second");
    let error = generate_fixture_pack(
        repo.path(),
        &second,
        &target_sha,
        &base_sha,
        governor.as_ref(),
    )
    .expect_err("a run waiting for the publication lock must observe cancellation");
    canceller.join().unwrap();
    drop(held_publication);

    assert!(crate::governor::is_cancellation(&error), "{error:#}");
    assert_no_success_surfaces(&second, ArtifactGenerationSeam::RunIndexPublication);
    assert_cancelled_pack_is_not_published(&second, ArtifactGenerationSeam::RunIndexPublication);
    let incomplete: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(second.join("00_summary/INCOMPLETE.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        incomplete["stage"],
        ArtifactGenerationSeam::RunIndexPublication.label()
    );
    #[cfg(unix)]
    assert_eq!(
        fs::read_link(output.path().join("latest")).unwrap(),
        PathBuf::from("first")
    );
}

#[test]
fn cancellation_after_latest_symlink_restores_predecessor() {
    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base_sha, target_sha) = init_advanced_base_fixture();
    let output = tempfile::tempdir().expect("output tempdir");
    let first = output.path().join("first");
    let governor = crate::governor::ResourceGovernor::new();
    generate_fixture_pack(repo.path(), &first, &target_sha, &base_sha, &governor)
        .expect("completed predecessor pack");

    #[cfg(unix)]
    {
        let latest = output.path().join("latest");
        assert_eq!(
            fs::read_link(&latest).expect("predecessor latest"),
            first.file_name().expect("first basename")
        );
    }

    let second = output.path().join("second");
    let cancel_governor = crate::governor::ResourceGovernor::new();
    let probe = generation_seam_test_hook::ProbeGuard::install(Some(
        ArtifactGenerationSeam::LatestAdvertisement,
    ));
    generate_fixture_pack(
        repo.path(),
        &second,
        &target_sha,
        &base_sha,
        &cancel_governor,
    )
    .expect_err("latest advertisement seam must restore the predecessor alias");
    drop(probe);

    #[cfg(unix)]
    {
        let latest = output.path().join("latest");
        assert_eq!(
            fs::read_link(&latest).expect("restored latest"),
            first.file_name().expect("first basename"),
            "cancel after writing latest must restore the predecessor, not leave the incomplete pack advertised"
        );
    }
    assert_cancelled_pack_is_not_published(&second, ArtifactGenerationSeam::LatestAdvertisement);
}

#[test]
fn rollback_failure_keeps_cancellation_identity_and_detail() {
    let error = preserve_primary_error_after_latest_rollback(
        crate::governor::Cancelled.into(),
        Err(anyhow::anyhow!("rollback storage fault")),
    );

    assert!(
        crate::governor::is_cancellation(&error),
        "rollback context must not replace the typed cancellation: {error:#}"
    );
    assert!(
        format!("{error:#}").contains("rollback storage fault"),
        "rollback detail must remain observable: {error:#}"
    );
}

#[test]
fn cancellation_that_arrives_during_rollback_remains_typed() {
    let governor = crate::governor::ResourceGovernor::new();
    let output = tempfile::tempdir().unwrap();
    for relative in CANCELLED_GENERATION_SUCCESS_SURFACES {
        let path = output.path().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "published success surface").unwrap();
    }
    let summary = output.path().join("00_summary");
    let cancellation_before_rollback = governor.is_cancelled();
    governor.cancel();

    let error = publication_failure_after_rollback(
        anyhow::anyhow!("publication storage fault"),
        cancellation_before_rollback,
        Err(anyhow::anyhow!("rollback storage fault")),
        &governor,
        output.path(),
        false,
    );

    assert!(
        crate::governor::is_cancellation(&error),
        "cancellation observed after rollback must remain typed: {error:#}"
    );
    let detail = format!("{error:#}");
    assert!(detail.contains("publication storage fault"), "{detail}");
    assert!(detail.contains("rollback storage fault"), "{detail}");
    for relative in CANCELLED_GENERATION_SUCCESS_SURFACES {
        assert!(
            !output.path().join(relative).exists(),
            "cancelled pack retained success surface {relative}"
        );
    }
    let incomplete: serde_json::Value =
        serde_json::from_slice(&fs::read(summary.join("INCOMPLETE.json")).unwrap()).unwrap();
    assert_eq!(incomplete["status"], "incomplete");
    assert_eq!(incomplete["reason"], "cancelled");
    assert_eq!(incomplete["stage"], "run index commit");
}

#[cfg(unix)]
#[test]
fn cancellation_at_publication_rollback_leaves_only_incomplete_unpublished_evidence() {
    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base_sha, target_sha) = init_advanced_base_fixture();
    let output = tempfile::tempdir().expect("output tempdir");
    let first = output.path().join("first");
    let governor = crate::governor::ResourceGovernor::new();
    generate_fixture_pack(repo.path(), &first, &target_sha, &base_sha, &governor)
        .expect("completed predecessor pack");

    let second = output.path().join("second");
    let cancel_governor = crate::governor::ResourceGovernor::new();
    crate::storage::arm_test_index_save_failure();
    let _rollback = publication_rollback_test_hook::RollbackGuard::install();
    let error = generate_fixture_pack(
        repo.path(),
        &second,
        &target_sha,
        &base_sha,
        &cancel_governor,
    )
    .expect_err("cancel at rollback must not publish the failed pack");

    assert!(crate::governor::is_cancellation(&error), "{error:#}");
    assert!(format!("{error:#}").contains("injected index save failure"));
    for relative in CANCELLED_GENERATION_SUCCESS_SURFACES {
        assert!(!second.join(relative).exists(), "retained {relative}");
    }
    assert!(second.join("00_summary/INCOMPLETE.json").exists());
    assert_eq!(
        fs::read_link(output.path().join("latest")).unwrap(),
        PathBuf::from("first")
    );
    assert!(
        crate::storage::RunIndex::load()
            .entries()
            .iter()
            .all(|entry| entry.path != second)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_during_shared_snapshot_cleanup_never_publishes_the_pack() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::time::Duration;

    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base_sha, target_sha) = init_advanced_base_fixture();
    let output = tempfile::tempdir().expect("output tempdir");
    let first = output.path().join("first");
    let first_governor = crate::governor::ResourceGovernor::new();
    generate_fixture_pack(repo.path(), &first, &target_sha, &base_sha, &first_governor)
        .expect("completed predecessor pack");

    let snapshot = crate::git::create_worktree_snapshot(repo.path(), &target_sha)
        .expect("shared target snapshot");
    let ledger = crate::ledger::TaskLedger::new();
    ledger.set_shared_snapshot(Some(snapshot));

    let pids = output.path().join("cleanup.pids");
    let shim = output.path().join("blocking-git");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nif [ \"$1\" = worktree ] && [ \"$2\" = remove ]; then\n  sleep 30 &\n  printf '%s %s\\n' \"$$\" \"$!\" > '{}'\n  wait\nfi\nexec git \"$@\"\n",
            pids.display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&shim).unwrap().permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&shim, permissions).unwrap();

    let governor = Arc::new(crate::governor::ResourceGovernor::new());
    let (generation_complete, generation_finished) = std::sync::mpsc::channel();
    let canceller = {
        let governor = Arc::clone(&governor);
        let pids = pids.clone();
        std::thread::spawn(move || {
            // Allow the preceding pack generation to finish, but retain a
            // finite fixture deadline and cancel owned work if it expires.
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while crate::proc::read_published_unix_pids(&pids, 2).is_none() {
                if std::time::Instant::now() >= deadline {
                    governor.cancel();
                    return Err("snapshot cleanup did not start within 30s");
                }
                assert!(
                    matches!(
                        generation_finished.try_recv(),
                        Err(std::sync::mpsc::TryRecvError::Empty)
                    ),
                    "generation ended before snapshot cleanup published its governed git child"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            governor.cancel();
            Ok(())
        })
    };
    let _git = crate::git::override_test_git_program(shim);
    let second = output.path().join("second");
    let result = crate::governor::with_run_scope(Arc::clone(&governor), async {
        crate::governor::blocking_stage(|| {
            generate_fixture_pack_with_ledger(
                repo.path(),
                &second,
                &target_sha,
                &base_sha,
                governor.as_ref(),
                &ledger,
            )
        })
    })
    .await;
    // Also wake the observer if generation fails or skips cleanup: absence of
    // the expected child must fail the test rather than leave the join waiting.
    let _ = generation_complete.send(());
    canceller.join().unwrap().expect("bounded cleanup observer");

    let error = result.expect_err("cancelled cleanup must abort before publication");
    assert!(crate::governor::is_cancellation(&error), "{error:#}");
    assert_eq!(
        fs::read_link(output.path().join("latest")).unwrap(),
        PathBuf::from("first")
    );
    assert_cancelled_pack_is_not_published(&second, ArtifactGenerationSeam::SharedSnapshotCleanup);
    let incomplete: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(second.join("00_summary/INCOMPLETE.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        incomplete["stage"],
        ArtifactGenerationSeam::SharedSnapshotCleanup.label()
    );

    let recorded = fs::read_to_string(&pids).unwrap();
    for (position, pid) in recorded
        .split_whitespace()
        .map(|pid| pid.parse::<i32>().unwrap())
        .enumerate()
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            // SAFETY: signal 0 only probes PIDs created and recorded by this test.
            if unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let state = std::process::Command::new("ps")
                    .args([
                        "-o",
                        "pid=,ppid=,pgid=,stat=,command=",
                        "-p",
                        &pid.to_string(),
                    ])
                    .output()
                    .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                    .unwrap_or_else(|error| format!("ps failed: {error}"));
                panic!(
                    "snapshot cleanup process {position} (pid {pid}) survived cancellation; test pid {}; state: {state}",
                    std::process::id()
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn artifact_generation_registry_is_exact_and_success_path_reaches_every_seam() {
    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let expected = ArtifactGenerationSeam::ALL;
    let last = expected.len() - 1;
    let mut duplicate = expected;
    duplicate[last] = duplicate[last - 1];
    let mut reordered = expected;
    reordered.swap(8, 9);
    assert_ne!(
        &expected[..last],
        expected.as_slice(),
        "missing seam accepted"
    );
    assert_ne!(duplicate, expected, "duplicate seam accepted");
    assert_ne!(reordered, expected, "reordered seams accepted");

    let (repo, base_sha, target_sha) = init_advanced_base_fixture();
    let output = tempfile::tempdir().expect("output tempdir");
    let output_dir = output.path().join("pack");
    let governor = crate::governor::ResourceGovernor::new();
    let probe = generation_seam_test_hook::ProbeGuard::install(None);
    let generated =
        generate_fixture_pack(repo.path(), &output_dir, &target_sha, &base_sha, &governor)
            .expect("positive-control artifact generation");
    let observed = probe.observed();
    drop(probe);

    assert_eq!(generated, output_dir);
    assert_eq!(
        observed, expected,
        "production callsites drifted from registry"
    );
    assert!(!output_dir.join("00_summary/INCOMPLETE.json").exists());
    for relative in CANCELLED_GENERATION_SUCCESS_SURFACES {
        if relative == "review.html" {
            assert!(
                !output_dir.join(relative).exists(),
                "dashboard is the only default HTML"
            );
            continue;
        }
        assert!(
            output_dir.join(relative).exists(),
            "positive control did not publish {relative}"
        );
    }
    #[cfg(unix)]
    if let Some(parent) = output_dir.parent() {
        let latest = parent.join("latest");
        assert!(
            latest.exists(),
            "positive control did not publish the latest symlink"
        );
        assert_eq!(
            fs::read_link(&latest).expect("latest symlink"),
            output_dir.file_name().expect("pack basename")
        );
    }
}

#[test]
fn cancellation_after_durable_publication_commit_does_not_relabel_the_run() {
    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base_sha, target_sha) = init_advanced_base_fixture();
    let output = tempfile::tempdir().expect("output tempdir");
    let output_dir = output.path().join("pack");
    let governor = crate::governor::ResourceGovernor::new();
    let _commit = publication_commit_test_hook::CommitGuard::install();

    let generated =
        generate_fixture_pack(repo.path(), &output_dir, &target_sha, &base_sha, &governor)
            .expect("a signal after the durable commit cannot cancel the completed run");

    assert_eq!(generated, output_dir);
    assert!(
        governor.is_cancelled(),
        "the probe must deliver the late cancel"
    );
    assert!(!output_dir.join("00_summary/INCOMPLETE.json").exists());
    for relative in CANCELLED_GENERATION_SUCCESS_SURFACES {
        if relative == "review.html" {
            assert!(
                !output_dir.join(relative).exists(),
                "dashboard is the only default HTML"
            );
            continue;
        }
        assert!(
            output_dir.join(relative).exists(),
            "completed publication lost {relative} after its commit point"
        );
    }
    #[cfg(unix)]
    assert_eq!(
        fs::read_link(output.path().join("latest")).unwrap(),
        PathBuf::from("pack")
    );
    assert!(
        crate::storage::RunIndex::load()
            .entries()
            .iter()
            .any(|entry| entry.path == output_dir),
        "durably committed pack must remain indexed"
    );
}

#[test]
fn junk_files_excluded_from_zip_and_manifest() {
    use std::fs::File;

    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();
    let summary = out.join("00_summary");
    fs::create_dir_all(&summary).expect("00_summary");

    // A real artifact that MUST survive both surfaces.
    fs::write(summary.join("RUN.json"), b"{\"ok\":true}").expect("RUN.json");
    // OS junk at the root AND nested — nested placement is what proves the
    // WalkDir traversal in both call sites filters below the top level.
    fs::write(out.join(".DS_Store"), b"junk").expect("root .DS_Store");
    fs::write(summary.join(".DS_Store"), b"junk").expect("nested .DS_Store");
    fs::write(out.join("Thumbs.db"), b"junk").expect("Thumbs.db");
    // Mutable MCP control files are useful beside the live pack but are not
    // immutable payload: stdout can still grow after MANIFEST generation.
    for control in ["RUNNING.json", "run.log", "run.stderr.log"] {
        fs::write(out.join(control), b"mutable control").expect("MCP control file");
    }

    generate_manifest(out).expect("generate_manifest");
    // SANITY.json is written after the manifest in production and must ride
    // along in the shipped archive, so create_zip requires it to be present.
    fs::write(summary.join("SANITY.json"), b"{\"valid\":true}").expect("SANITY.json");
    create_zip(out, false).expect("create_zip");

    let is_junk = |name: &str| {
        matches!(
            Path::new(name).file_name().and_then(|n| n.to_str()),
            Some(".DS_Store") | Some("Thumbs.db")
        )
    };

    // MANIFEST.json must list RUN.json and no junk.
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(summary.join("MANIFEST.json")).expect("read manifest"),
    )
    .expect("parse manifest");
    let manifest_paths: Vec<&str> = manifest["files"]
        .as_array()
        .expect("files array")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert!(
        manifest_paths.iter().any(|p| p.ends_with("RUN.json")),
        "MANIFEST.json must contain the real artifact, got {manifest_paths:?}"
    );
    assert!(
        !manifest_paths.iter().any(|p| is_junk(p)),
        "MANIFEST.json must not list OS junk, got {manifest_paths:?}"
    );
    assert!(
        !manifest_paths
            .iter()
            .any(|path| MCP_CONTROL_FILES.contains(path)),
        "MANIFEST.json must not hash mutable MCP control files: {manifest_paths:?}"
    );

    // The shipped ZIP must contain RUN.json and no junk.
    let mut zip = zip::ZipArchive::new(File::open(out.join("artifacts.zip")).expect("open zip"))
        .expect("read zip");
    let zip_names: Vec<String> = (0..zip.len())
        .map(|i| {
            zip.by_index(i)
                .expect("zip entry")
                .name()
                .expect("valid ZIP filename")
                .into_owned()
        })
        .collect();
    assert!(
        zip_names.iter().any(|n| n.ends_with("RUN.json")),
        "artifacts.zip must contain the real artifact, got {zip_names:?}"
    );
    assert!(
        !zip_names.iter().any(|n| is_junk(n)),
        "artifacts.zip must not ship OS junk, got {zip_names:?}"
    );
    assert!(
        !zip_names
            .iter()
            .any(|name| MCP_CONTROL_FILES.contains(&name.as_str())),
        "artifacts.zip must not ship mutable MCP control files: {zip_names:?}"
    );
    // The shipped pack must be self-validating: RUN.json (source of truth),
    // MANIFEST.json (integrity) and SANITY.json (verdict) all ride along.
    for required in [
        "00_summary/RUN.json",
        "00_summary/MANIFEST.json",
        "00_summary/SANITY.json",
    ] {
        assert!(
            zip_names.iter().any(|n| n.replace('\\', "/") == required),
            "artifacts.zip must contain {required}, got {zip_names:?}"
        );
    }
}

#[test]
fn portable_zip_redacts_host_metadata_and_rehashes_its_export_manifest() {
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    use std::io::Read;

    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();
    let summary = out.join("00_summary");
    fs::create_dir_all(&summary).expect("summary");
    let host = "/private/prview-fixture";
    let previous = format!("{host}/previous/report.json");

    fs::write(
        summary.join("RUN.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "repo": {"root": format!("{host}/repo")},
            "artifacts_root": format!("{host}/out"),
            "regression": {"tests": {"coverage_comparison": {"source": {"report_path": previous}}}},
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        summary.join("EXECUTION_ROOTS.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "caller_root": format!("{host}/caller"),
            "execution_repo": format!("{host}/execution"),
            "target_root": format!("{host}/snapshot"),
            "output_root": format!("{host}/out"),
            "path_encoding": "utf8_lossy_display",
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        out.join("report.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "regression": {"tests": {"coverage_comparison": {"source": {"report_path": previous}}}},
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        summary.join("PROVENANCE.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "checks": [{"cwd": format!("{host}/execution")}],
        }))
        .unwrap(),
    )
    .unwrap();
    fs::create_dir_all(out.join("20_quality")).unwrap();
    fs::write(
        out.join("20_quality/cargo.result.json"),
        serde_json::to_string_pretty(&serde_json::json!({"cwd": format!("{host}/execution")}))
            .unwrap(),
    )
    .unwrap();
    for surface in ["PR_REVIEW.md", "REVIEW_SUMMARY.md", "review.html"] {
        fs::write(
            out.join(surface),
            format!("previous: {previous}; root: {host}/out"),
        )
        .unwrap();
    }
    fs::write(
        out.join("dashboard.html"),
        "Coverage trend: previous run previous (/private/prview-fixt… | 1 commit)",
    )
    .unwrap();
    // Patches are user evidence: the export boundary must not rewrite them.
    fs::create_dir_all(out.join("10_diff")).unwrap();
    fs::write(
        out.join("10_diff/full.patch"),
        format!("+path = {host}/user-data\n"),
    )
    .unwrap();

    generate_manifest(out).expect("manifest");
    fs::write(summary.join("SANITY.json"), b"{\"valid\":true}").unwrap();
    create_zip(out, false).expect("portable zip");

    assert!(
        fs::read_to_string(summary.join("RUN.json"))
            .unwrap()
            .contains(host),
        "the local registry remains the operational record"
    );

    let mut archive = zip::ZipArchive::new(std::fs::File::open(out.join("artifacts.zip")).unwrap())
        .expect("open portable zip");
    let mut exported = BTreeMap::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        let name = entry.name().unwrap().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        exported.insert(name, bytes);
    }
    for surface in [
        "00_summary/RUN.json",
        "00_summary/EXECUTION_ROOTS.json",
        "00_summary/PROVENANCE.json",
        "20_quality/cargo.result.json",
        "report.json",
        "PR_REVIEW.md",
        "REVIEW_SUMMARY.md",
        "dashboard.html",
        "review.html",
    ] {
        assert!(
            !String::from_utf8_lossy(exported.get(surface).unwrap()).contains(host),
            "portable {surface} leaked a host locator"
        );
    }
    assert!(
        !String::from_utf8_lossy(exported.get("dashboard.html").unwrap())
            .contains("/private/prview-fixt"),
        "the dashboard's abbreviated history summary must not leak a host prefix"
    );
    assert_eq!(
        exported.get("10_diff/full.patch").unwrap(),
        format!("+path = {host}/user-data\n").as_bytes(),
        "user patch evidence must not be rewritten"
    );

    let run: serde_json::Value =
        serde_json::from_slice(exported["00_summary/RUN.json"].as_slice()).unwrap();
    assert_eq!(run["artifacts_root"], ".");
    assert_eq!(
        run["repo"]["root"],
        "reviewed-repository (local; not included)"
    );
    let roots: serde_json::Value =
        serde_json::from_slice(exported["00_summary/EXECUTION_ROOTS.json"].as_slice()).unwrap();
    assert_eq!(roots["output_root"], ".");
    assert_eq!(roots["path_encoding"], "portable_roles");

    let manifest: serde_json::Value =
        serde_json::from_slice(exported["00_summary/MANIFEST.json"].as_slice()).unwrap();
    for entry in manifest["files"].as_array().unwrap() {
        let path = entry["path"].as_str().unwrap();
        let mut hasher = Sha256::new();
        hasher.update(exported.get(path).unwrap());
        assert_eq!(
            entry["sha256"],
            format!("{:x}", hasher.finalize()),
            "{path}"
        );
    }
}

#[test]
fn portable_zip_redacts_real_dashboard_truncated_coverage_summary_without_corrupting_dom() {
    use std::io::Read;

    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();
    let summary = out.join("00_summary");
    fs::create_dir_all(&summary).expect("summary");

    let host_prefix = "/private/var/folders/prview-secret";
    let previous_report =
        format!("{host_prefix}/workspace/team-alpha/previous-run-archive/report.json");

    fs::write(
        summary.join("RUN.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "repo": {"root": format!("{host_prefix}/repo")},
            "artifacts_root": format!("{host_prefix}/out"),
            "regression": {"tests": {"coverage_comparison": {"source": {"report_path": previous_report}}}},
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        out.join("report.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "regression": {"tests": {"coverage_comparison": {"source": {"report_path": previous_report}}}},
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        out.join("PR_REVIEW.md"),
        format!(
            "# PR Review\n\nCoverage trend: previous run `2026-12-21_231000` (`{previous_report}`) was found but is not comparable (stale); no trend or historical regression is derived.\n"
        ),
    )
    .unwrap();

    let mut config = test_config_builder()
        .repo_root(out.to_path_buf())
        .profile(test_rust_profile(true))
        .build();
    config.target = Some("feature/portable-zip".to_string());
    config.bases = vec!["main".to_string()];

    let diffs = vec![Diff {
        base: "main".into(),
        target: "feature/portable-zip".into(),
        base_commit_id: "1111111111111111111111111111111111111111".into(),
        target_commit_id: "2222222222222222222222222222222222222222".into(),
        stats: DiffStats {
            files_changed: 1,
            additions: 10,
            deletions: 2,
            copied: 0,
        },
        files: vec![FileChange {
            path: "src/lib.rs".into(),
            status: FileStatus::Modified,
            additions: 10,
            deletions: 2,
        }],
        commits: vec![CommitInfo {
            id: "2222222222222222222222222222222222222222".into(),
            short_id: "2222222".into(),
            message: "feat: harden zip redaction (verified)".into(),
            author: "dev".into(),
            email: "dev@example.com".into(),
            date: "2026-12-22".into(),
        }],
    }];
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let ctx = build_dashboard_context(DashboardContextInput {
        review_range: &ReviewRange::default(),
        config: &config,
        scope: None,
        checks: &[],
        heuristics: None,
        inline: &inline,
        breaking: Vec::new(),
        rust_api_delta: None,
        coverage: CoverageDelta {
            total_source: 1,
            covered_count: 1,
            pct: Some(100),
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        diff_dir: out,
        skipped_checks: Vec::new(),
        out_dir: out,
        diffs: &diffs,
        ownership_map: Vec::new(),
        clean_comparison: CleanComparison::for_test(true, true),
        snapshot_integrity: None,
        provenance: &ProvenanceConsistency::default(),
    });

    dashboard::generate(out, &config, &diffs, &[], None, &ctx, None)
        .expect("generate real dashboard");

    let local_dashboard = fs::read_to_string(out.join("dashboard.html")).expect("local dashboard");
    assert!(
        local_dashboard.contains(&format!(
            "Coverage trend: previous run 2026-12-21_231000 ({host_prefix}"
        )),
        "precondition: real dashboard must contain truncated coverage summary prefix"
    );
    assert!(
        local_dashboard.contains("… | 1 commits | 1 files</span>"),
        "precondition: real dashboard summary must truncate with ellipsis and no closing ')'"
    );

    generate_manifest(out).expect("manifest");
    fs::write(summary.join("SANITY.json"), b"{\"valid\":true}").unwrap();
    create_zip(out, false).expect("portable zip");

    let mut archive = zip::ZipArchive::new(std::fs::File::open(out.join("artifacts.zip")).unwrap())
        .expect("open portable zip");
    let mut exported_dashboard = String::new();
    archive
        .by_name("dashboard.html")
        .expect("dashboard.html in zip")
        .read_to_string(&mut exported_dashboard)
        .unwrap();

    assert!(
        !exported_dashboard.contains(host_prefix),
        "portable dashboard.html must not leak the host prefix"
    );
    assert!(
        exported_dashboard.contains(
            "Coverage trend: previous run 2026-12-21_231000 (local-registry previous-run report (not included))… | 1 commits | 1 files</span>"
        ),
        "truncated coverage summary must redact locator cleanly while keeping summary suffix and closing span"
    );
    assert!(
        exported_dashboard.contains(r#"<div id="section-narrative__body" class="section-body">"#),
        "narrative body container immediately after summary span must remain intact"
    );
    assert!(
        exported_dashboard.contains(r#"data-section-id="section-commits""#),
        "downstream commits section must not be deleted by coverage summary redaction"
    );
    assert!(
        exported_dashboard.contains("</html>"),
        "document tail must remain intact"
    );
}

#[test]
fn redact_dashboard_coverage_summary_handles_comparable_windows_unc_and_multiple_occurrences() {
    let html = concat!(
        r#"<span class="section-summary">Coverage trend: previous run r0 (local-registry previous-run report (not included)) | 1 commits | 1 files</span>"#,
        r#"<span class="section-summary">Coverage trend compares source/test-change matching with previous run r1 (/private/var/folders/deep/path… | 2 commits | 3 files</span>"#,
        r#"<div id="section-narrative__body">(must stay intact)</div>"#,
        r#"<span class="section-summary">Coverage trend: previous run r2 (C:\Users\alice\AppData\Local\prview\prev… | 1 commits | 2 files</span>"#,
        r#"<span class="section-summary">Coverage trend compares source/test-change matching with previous run r3 (D:/work/team/runs/prev… | 3 commits | 4 files</span>"#,
        r#"<span class="section-summary">Coverage trend: previous run r4 (\\fileserver\share\prview\runs\prev… | 1 commits | 1 files</span>"#,
        r#"<span class="section-summary">Coverage trend: previous run r5 (/short/report.json) was found but is not comparable (stale)… | 1 commits | 1 files</span>"#,
        r#"<span class="section-summary">Coverage trend: previous run r6 (/Users/alice/Project (v2)/prev… | 1 commits | 1 files</span>"#,
    );

    let redacted = redact_dashboard_coverage_summary(html);

    assert!(
        redacted.contains(
            r#"<span class="section-summary">Coverage trend: previous run r0 (local-registry previous-run report (not included)) | 1 commits | 1 files</span>"#
        ),
        "non-host first occurrence must stay intact and not abort subsequent scanning"
    );
    assert!(
        redacted.contains(
            r#"<span class="section-summary">Coverage trend compares source/test-change matching with previous run r1 (local-registry previous-run report (not included))… | 2 commits | 3 files</span><div id="section-narrative__body">(must stay intact)</div>"#
        ),
        "Comparable prefix with truncated Unix path must redact without crossing </span>"
    );
    assert!(
        redacted.contains(
            r#"<span class="section-summary">Coverage trend: previous run r2 (local-registry previous-run report (not included))… | 1 commits | 2 files</span>"#
        ),
        "Windows drive backslash path must be redacted"
    );
    assert!(
        redacted.contains(
            r#"<span class="section-summary">Coverage trend compares source/test-change matching with previous run r3 (local-registry previous-run report (not included))… | 3 commits | 4 files</span>"#
        ),
        "Comparable prefix with Windows drive forward-slash path must be redacted"
    );
    assert!(
        redacted.contains(
            r#"<span class="section-summary">Coverage trend: previous run r4 (local-registry previous-run report (not included))… | 1 commits | 1 files</span>"#
        ),
        "Windows UNC path must be redacted"
    );
    assert!(
        redacted.contains(
            r#"<span class="section-summary">Coverage trend: previous run r5 (local-registry previous-run report (not included)) was found but is not comparable (stale)… | 1 commits | 1 files</span>"#
        ),
        "closed parenthesized host path before ellipsis must strip only the locator"
    );
    assert!(
        redacted.contains(
            r#"<span class="section-summary">Coverage trend: previous run r6 (local-registry previous-run report (not included))… | 1 commits | 1 files</span>"#
        ),
        "nested parentheses inside truncated path must be fully redacted"
    );
    for forbidden in [
        "/private/var/folders",
        r"C:\Users\alice",
        "D:/work/team",
        r"\\fileserver\share",
        "/short/report.json",
        "/Users/alice/Project",
    ] {
        assert!(
            !redacted.contains(forbidden),
            "redacted summary must not leak {forbidden}"
        );
    }
}

#[test]
fn rewrite_portable_manifest_normalizes_windows_backslash_paths() {
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    let run_bytes = br#"{"repo":{"root":"reviewed-repository (local; not included)"}}"#.to_vec();
    let result_bytes = br#"{"cwd":"reviewed-repository (local; not included)"}"#.to_vec();
    let manifest_json = serde_json::json!({
        "schema_version": "1.0",
        "file_count": 3,
        "files": [
            {
                "path": r"00_summary\RUN.json",
                "sha256": "stale-run-hash",
                "size": 999
            },
            {
                "path": r"20_quality\cargo.result.json",
                "sha256": "stale-result-hash",
                "size": 888
            },
            {
                "path": r"10_diff\full.patch",
                "sha256": "unchanged-patch-hash",
                "size": 42
            }
        ]
    });

    let mut entries = BTreeMap::new();
    entries.insert("00_summary/RUN.json".to_owned(), run_bytes.clone());
    entries.insert(
        "20_quality/cargo.result.json".to_owned(),
        result_bytes.clone(),
    );
    entries.insert(
        "00_summary/MANIFEST.json".to_owned(),
        serde_json::to_vec_pretty(&manifest_json).unwrap(),
    );

    rewrite_portable_manifest(&mut entries).expect("rewrite manifest");

    let rewritten: serde_json::Value =
        serde_json::from_slice(&entries["00_summary/MANIFEST.json"]).unwrap();
    let files = rewritten["files"].as_array().unwrap();

    let run_entry = files
        .iter()
        .find(|entry| entry["path"] == "00_summary/RUN.json")
        .expect("normalized RUN.json entry");
    assert_eq!(
        run_entry["sha256"],
        format!("{:x}", Sha256::digest(&run_bytes))
    );
    assert_eq!(run_entry["size"], run_bytes.len());

    let result_entry = files
        .iter()
        .find(|entry| entry["path"] == "20_quality/cargo.result.json")
        .expect("normalized cargo.result.json entry");
    assert_eq!(
        result_entry["sha256"],
        format!("{:x}", Sha256::digest(&result_bytes))
    );
    assert_eq!(result_entry["size"], result_bytes.len());

    let patch_entry = files
        .iter()
        .find(|entry| entry["path"] == "10_diff/full.patch")
        .expect("normalized full.patch entry");
    assert_eq!(patch_entry["sha256"], "unchanged-patch-hash");
    assert_eq!(patch_entry["size"], 42);
}

#[test]
fn portable_loop_excerpts_disclose_local_path_replacements() {
    let root = "/tmp/local-review-fixture";
    let source = format!("for item in items {{ use_at(item.clone(), \"{root}\"); }}");
    let patch = format!("+{source}\n");
    let report = serde_json::json!({
        "regression": {"perf": {"clone_collect_hits": [
            {"file": "src/lib.rs", "new_line": 1, "snippet": source},
            {"file": "src/lib.rs", "new_line": 2, "snippet": "item.clone()"}
        ]}}
    });
    let mut run = report.clone();
    run["repo"] = serde_json::json!({"root": root});
    let embedded = dashboard::escape_embedded_json(&report.to_string());
    let html = format!(r#"<script id="report-data" type="application/json">{embedded}</script>"#);
    let mut entries = std::collections::BTreeMap::from([
        (
            "report.json".to_string(),
            serde_json::to_vec(&report).unwrap(),
        ),
        (
            "00_summary/RUN.json".to_string(),
            serde_json::to_vec(&run).unwrap(),
        ),
        ("10_diff/full.patch".to_string(), patch.as_bytes().to_vec()),
        ("dashboard.html".to_string(), html.into_bytes()),
    ]);
    redact_portable_zip_entries(&mut entries).unwrap();
    assert_eq!(entries["10_diff/full.patch"], patch.as_bytes());
    for name in ["report.json", "00_summary/RUN.json", "dashboard.html"] {
        let text = std::str::from_utf8(&entries[name]).unwrap();
        assert!(!text.contains(root), "{name}");
        let json = if name.ends_with(".html") {
            text.split_once('>')
                .unwrap()
                .1
                .split_once("</script>")
                .unwrap()
                .0
        } else {
            text
        };
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let hits = &value["regression"]["perf"]["clone_collect_hits"];
        assert_eq!(hits[0]["snippet_redacted"], true, "{name}");
        assert!(hits[1].get("snippet_redacted").is_none());
        assert_eq!(hits[1]["snippet"], "item.clone()");
    }
}

#[test]
fn portable_zip_redacts_html_and_json_escaped_host_paths() {
    use std::collections::BTreeMap;

    let unix_special = r#"/private/O'Connor & Sons/<team>"repo""#;
    let win_special = r"C:\Users\O'Connor & Sons\repo";

    let run_json = serde_json::to_vec_pretty(&serde_json::json!({
        "repo": {"root": unix_special},
        "artifacts_root": win_special,
        "notes": format!("checked {win_special} and {unix_special}"),
    }))
    .unwrap();
    let report_json = serde_json::to_vec_pretty(&serde_json::json!({
        "checks": [{
            "cwd": win_special,
            "output": format!("failed in {win_special}\\src and {unix_special}/lib"),
        }],
    }))
    .unwrap();
    let result_json = serde_json::to_vec_pretty(&serde_json::json!({
        "cwd": unix_special,
        "detail": format!("dir={win_special}"),
    }))
    .unwrap();

    // Mimic dashboard.html with hex HTML escaping, literal-apos markdown HTML,
    // embedded JSON <script>, and double-JSON + HTML-escaped <template>.
    let raw_run_text = String::from_utf8(run_json.clone()).unwrap();
    let template_encoded_run =
        escape_html_with_apos(&serde_json::to_string(&raw_run_text).unwrap(), "&#x27;");
    let embedded_report_script =
        dashboard::escape_embedded_json(std::str::from_utf8(&report_json).unwrap());
    let dashboard_html = format!(
        concat!(
            "<p>{hex_unix}</p>",
            "<p>{text_unix}</p>",
            "<p>{hex_win}</p>",
            "<template data-evidence-content=\"00_summary/RUN.json\"><pre>{template_run}</pre></template>",
            "<script id=\"report-data\" type=\"application/json\">{report_script}</script>",
        ),
        hex_unix = escape_html_with_apos(unix_special, "&#x27;"),
        text_unix = escape_html_with_apos(unix_special, "'"),
        hex_win = escape_html_with_apos(win_special, "&#x27;"),
        template_run = template_encoded_run,
        report_script = embedded_report_script,
    );
    let review_html = format!(
        "<p>{dec_unix}</p><p>{dec_win}</p>",
        dec_unix = escape_html_with_apos(unix_special, "&#39;"),
        dec_win = escape_html_with_apos(win_special, "&#39;"),
    );

    let mut entries = BTreeMap::new();
    entries.insert("00_summary/RUN.json".to_owned(), run_json);
    entries.insert("report.json".to_owned(), report_json);
    entries.insert("20_quality/cargo.result.json".to_owned(), result_json);
    entries.insert("dashboard.html".to_owned(), dashboard_html.into_bytes());
    entries.insert("review.html".to_owned(), review_html.into_bytes());

    redact_portable_zip_entries(&mut entries).expect("redact escaped variants");

    for json_surface in [
        "00_summary/RUN.json",
        "report.json",
        "20_quality/cargo.result.json",
    ] {
        let parsed: serde_json::Value = serde_json::from_slice(&entries[json_surface])
            .unwrap_or_else(|err| panic!("{json_surface} must remain valid JSON: {err}"));
        assert!(parsed.is_object(), "{json_surface} must stay a JSON object");
    }

    let forbidden_tokens = [
        "O'Connor",
        r"O\u0027Connor",
        "O&#39;Connor",
        "O&#x27;Connor",
        "&amp; Sons",
        r"C:\Users",
        r"C:\\Users",
        r"C:\\\\Users",
        "/private/",
    ];
    for (surface, bytes) in &entries {
        let text = String::from_utf8_lossy(bytes);
        for token in forbidden_tokens {
            assert!(
                !text.contains(token),
                "{surface} leaked escaped host token `{token}`:\n{text}"
            );
        }
    }
}

#[test]
fn create_zip_preserves_unicode_names_and_binary_payloads() {
    use std::io::Read;

    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();
    fs::create_dir_all(out.join("00_summary")).expect("summary directory");
    fs::create_dir_all(out.join("30_context")).expect("context directory");
    let path = "30_context/zażółć-🦀.bin";
    let payload: Vec<u8> = (0..=255).cycle().take(4096).collect();
    fs::write(out.join(path), &payload).expect("binary artifact");
    fs::write(out.join("00_summary/RUN.json"), b"{}").expect("run metadata");
    generate_manifest(out).expect("manifest");
    fs::write(out.join("00_summary/SANITY.json"), b"{\"valid\":true}").expect("sanity");
    create_zip(out, false).expect("zip with required metadata");

    let mut archive =
        zip::ZipArchive::new(std::fs::File::open(out.join("artifacts.zip")).expect("zip"))
            .expect("read archive");
    let mut entry = archive.by_name(path).expect("exact Unicode filename");
    assert_eq!(entry.compression(), zip::CompressionMethod::Deflated);
    let mut restored = Vec::new();
    entry
        .read_to_end(&mut restored)
        .expect("read compressed bytes");
    assert_eq!(restored, payload);
}

#[test]
fn create_zip_rejects_pack_missing_metadata() {
    // A pack whose SANITY.json was never written must not be shipped: the
    // archive would fail a consumer's own required-files check. create_zip
    // must catch the incomplete pack instead of emitting a silent success.
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();
    let summary = out.join("00_summary");
    fs::create_dir_all(&summary).expect("00_summary");
    fs::write(summary.join("RUN.json"), b"{\"ok\":true}").expect("RUN.json");
    generate_manifest(out).expect("generate_manifest");
    // Deliberately omit SANITY.json.

    let err = create_zip(out, false).expect_err("create_zip must reject an incomplete pack");
    assert!(
        err.to_string().contains("SANITY.json"),
        "error must name the missing metadata, got: {err}"
    );
}
use crate::artifacts::signal::{BreakingKind, BreakingRisk};
use crate::checks::{CheckProvenance, CheckStatus};
use crate::cli::ExecutionMode;
use crate::config::{
    test_config_builder, test_generic_profile, test_js_profile, test_rust_profile,
};
use crate::git::{CommitInfo, DiffStats, FileChange, FileStatus, Repository, ResolvedRef, git_cmd};
use crate::policy::{PolicyConfig, PolicyMode, PolicySeverity};
use std::time::Duration;

#[test]
fn api_delta_no_diff_only_runtime() {
    let production = include_str!("mod.rs");
    assert!(production.contains("compare_rust_api_revisions_isolated("));
    assert!(!production.contains("compare_rust_api_revisions("));
    for phase in ["rust-api.fast-preset-unknown", "rust-api.isolated-worker"] {
        assert!(
            production.contains(phase),
            "the Rust API stage and RUN timing must name {phase}"
        );
    }
    assert!(production.contains("analyze_js_ts_public_api_diff(&patch_texts)"));
    assert!(production.contains("analyze_js_ts_breaking_changes(&patch_texts)"));
    assert!(production.contains("production_env_patches(&patch_texts,"));
    assert!(production.contains("analyze_rust_env_requirements(&env_patches)"));
    assert!(
        !production.contains("generate_public_api_diff(&quality_dir, &patch_texts)"),
        "Rust production must never return to the diff-only PUBLIC_API backend"
    );
    assert!(
        !production.contains("analyze_all_breaking_changes(&patch_texts)"),
        "Rust production must never return to the diff-only BREAKING backend"
    );
}

#[test]
fn rust_api_worker_activation_precedes_public_cli_parsing() {
    let main = include_str!("../main.rs");
    let worker = main
        .find("match private_worker_mode(")
        .expect("private worker activation");
    let cli_parse = main
        .find("runtime_command().get_matches()")
        .expect("public CLI parser");
    assert!(worker < cli_parse);
    assert!(main.contains("run_private_rust_api_worker()"));
}

#[test]
fn js_ts_legacy_breaking_path_never_observes_rust_patch_lines() {
    let patch = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +0,0 @@\n-pub fn rust_only() {}\ndiff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1 +0,0 @@\n-export function js_only() {}\n";
    let findings = signal::analyze_js_ts_breaking_changes(&[patch.to_owned()]);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].file, "src/api.ts");
    assert!(findings[0].line.contains("js_only"));
    assert!(
        findings
            .iter()
            .all(|finding| !finding.line.contains("rust_only"))
    );
}

#[test]
fn marker_like_hunk_content_survives_both_legacy_api_adapters() {
    let patch = "diff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1,2 +1,2 @@\n--- content collision\n-export function removed_after_collision() {}\n+++ content collision\n+export function added_after_collision() {}\n";

    let public = signal::analyze_js_ts_public_api_diff(&[patch.to_owned()]);
    assert!(
        public
            .removed
            .iter()
            .any(|finding| finding.signature.contains("removed_after_collision"))
    );
    assert!(
        public
            .added
            .iter()
            .any(|finding| finding.signature.contains("added_after_collision"))
    );

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch.to_owned()]);
    assert!(
        breaking
            .iter()
            .any(|finding| finding.line.contains("removed_after_collision"))
    );
}

#[test]
fn malformed_marker_identity_never_reclassifies_rust_for_either_legacy_adapter() {
    for patch in [
        "diff --git a/src/lib.rs b/src/api.ts\n--- a/src/fake.ts\n+++ b/src/api.ts\n@@ -1 +1 @@\n-pub fn rust_secret() {}\n+export function js_added() {}\n",
        "diff --git a/src/api.ts b/src/lib.rs\n--- a/src/api.ts\n+++ b/src/fake.ts\n@@ -1 +1 @@\n-export function js_secret() {}\n+pub fn rust_added() {}\n",
        "diff --git \"a/src/lib.rs\" \"b/src/quoted\\040api.ts\"\n--- \"a/src/fake\\040api.ts\"\n+++ \"b/src/quoted\\040api.ts\"\n@@ -1 +1 @@\n-pub fn quoted_rust_secret() {}\n+export function quoted_js_added() {}\n",
        "diff --git a/src/lib.rs b/src/api.ts\nsimilarity index 61%\nrename from src/lib.rs\nrename to src/api.ts\n@@ -1 +1 @@\n-pub fn markerless_rust_secret() {}\n+export function markerless_js_added() {}\n",
    ] {
        let filtered = signal::js_ts_patch_sections(patch);
        assert_eq!(filtered, "", "{patch}");

        let public = signal::analyze_js_ts_public_api_diff(&[patch.to_owned()]);
        assert!(public.added.is_empty(), "{patch}");
        assert!(public.removed.is_empty(), "{patch}");

        let breaking = signal::analyze_js_ts_breaking_changes(&[patch.to_owned()]);
        assert!(breaking.is_empty(), "{patch}");
    }
}

#[test]
fn cross_language_rust_to_ts_keeps_only_the_js_added_side() {
    let patch = "diff --git a/src/lib.rs b/src/api.ts\nsimilarity index 61%\nrename from src/lib.rs\nrename to src/api.ts\n--- a/src/lib.rs\n+++ b/src/api.ts\n@@ -1 +1 @@\n-pub fn rust_removed() {}\n+export function js_added() {}\n";
    let filtered = signal::js_ts_patch_sections(patch);
    assert!(filtered.contains("js_added"));
    assert!(!filtered.contains("rust_removed"));
    assert!(!filtered.contains("src/lib.rs"));

    let public = signal::analyze_js_ts_public_api_diff(&[patch.to_owned()]);
    assert!(
        public
            .added
            .iter()
            .any(|finding| finding.signature.contains("js_added"))
    );
    assert!(public.removed.is_empty());

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch.to_owned()]);
    assert!(breaking.iter().all(|finding| {
        !finding.line.contains("rust_removed") && !finding.file.ends_with(".rs")
    }));
}

#[test]
fn cross_language_ts_to_rust_keeps_only_the_js_removed_side() {
    let patch = "diff --git a/src/api.ts b/src/lib.rs\nsimilarity index 61%\nrename from src/api.ts\nrename to src/lib.rs\n--- a/src/api.ts\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-export function js_removed() {}\n+pub fn rust_added() {}\n";
    let filtered = signal::js_ts_patch_sections(patch);
    assert!(filtered.contains("js_removed"));
    assert!(!filtered.contains("rust_added"));
    assert!(!filtered.contains("src/lib.rs"));

    let public = signal::analyze_js_ts_public_api_diff(&[patch.to_owned()]);
    assert!(
        public
            .removed
            .iter()
            .any(|finding| finding.signature.contains("js_removed"))
    );
    assert!(public.added.is_empty());

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch.to_owned()]);
    assert!(breaking.iter().any(|finding| {
        finding.file == "src/api.ts"
            && finding.line.contains("js_removed")
            && matches!(finding.kind, BreakingKind::RemovedSymbol { .. })
    }));
    assert!(
        breaking.iter().all(|finding| {
            !finding.line.contains("rust_added") && !finding.file.ends_with(".rs")
        })
    );
}

#[test]
fn quoted_and_unquoted_space_js_paths_survive_both_legacy_adapters() {
    // One file: the same export with other parameter types is one signature
    // change, reported under the decoded path.
    let quoted = "diff --git \"a/src/quoted\\040api.ts\" \"b/src/quoted\\040api.ts\"\n--- \"a/src/quoted\\040api.ts\"\n+++ \"b/src/quoted\\040api.ts\"\n@@ -1 +1 @@\n-export function api(value: number): number { return value; }\n+export function api(value: string): string { return value; }\n";
    let filtered = signal::js_ts_patch_sections(quoted);
    assert!(filtered.contains("export function api"));

    let public = signal::analyze_js_ts_public_api_diff(&[quoted.to_owned()]);
    assert!(
        public.changed.iter().any(|change| {
            change.file == "src/quoted api.ts"
                && change.before.contains("value: number")
                && change.after.contains("value: string")
        }),
        "{filtered}"
    );
    assert!(
        public.removed.is_empty() && public.added.is_empty(),
        "{filtered}"
    );

    let breaking = signal::analyze_js_ts_breaking_changes(&[quoted.to_owned()]);
    assert!(breaking.iter().any(|finding| {
        finding.file == "src/quoted api.ts"
            && matches!(
                &finding.kind,
                BreakingKind::ChangedSignature { before, after }
                    if before.contains("value: number") && after.contains("value: string")
            )
    }));

    // A rename: each side keeps its own spaced path, so the old module's
    // export is a removal there and the new module's an addition.
    let renamed = "diff --git a/src/plain old.ts b/src/plain new.ts\n--- a/src/plain old.ts\n+++ b/src/plain new.ts\n@@ -1 +1 @@\n-export function api(value: number): number { return value; }\n+export function api(value: string): string { return value; }\n";
    let filtered = signal::js_ts_patch_sections(renamed);
    assert!(filtered.contains("export function api"));

    let public = signal::analyze_js_ts_public_api_diff(&[renamed.to_owned()]);
    assert_eq!(public.removed.len(), 1, "{filtered}");
    assert_eq!(public.removed[0].file, "src/plain old.ts");
    assert!(public.removed[0].signature.contains("value: number"));
    assert_eq!(public.added.len(), 1, "{filtered}");
    assert_eq!(public.added[0].file, "src/plain new.ts");
    assert!(public.added[0].signature.contains("value: string"));
    assert!(public.changed.is_empty(), "{filtered}");

    let breaking = signal::analyze_js_ts_breaking_changes(&[renamed.to_owned()]);
    assert!(breaking.iter().any(|finding| {
        finding.file == "src/plain old.ts"
            && finding.line.contains("value: number")
            && matches!(finding.kind, BreakingKind::RemovedSymbol { .. })
    }));
}

/// A copy section's `-` lines say how the new copy differs from a source that
/// still exists: reformatting an export only in the copy removes nothing from
/// the source, and changes no signature of it.
#[test]
fn js_ts_copy_section_reports_no_removal_from_its_source() {
    let patch = "diff --git a/src/base.ts b/src/copy.ts\nsimilarity index 80%\ncopy from src/base.ts\ncopy to src/copy.ts\n--- a/src/base.ts\n+++ b/src/copy.ts\n@@ -1,3 +1,3 @@\n export const a = 1;\n-export function api(value: number): number { return value; }\n+export function api(value: string): string { return value; }\n export const c = 3;\n";

    let public = signal::analyze_js_ts_public_api_diff(&[patch.to_owned()]);
    assert!(public.removed.is_empty(), "{:?}", public.removed);
    assert!(public.changed.is_empty(), "{:?}", public.changed);

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch.to_owned()]);
    assert!(
        breaking.iter().all(|finding| finding.file != "src/base.ts"
            && !matches!(
                finding.kind,
                BreakingKind::RemovedSymbol { .. } | BreakingKind::ChangedSignature { .. }
            )),
        "{breaking:?}"
    );
}

#[test]
fn js_ts_re_exports_keep_their_removal_and_addition_in_both_api_artifacts() {
    // A re-export binds no single name the pairing could match, so neither
    // artifact may drop it: what importers of `src/api.ts` can reach changed.
    let patch = "diff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1,8 +1,2 @@\n-export { foo } from './foo';\n-export * from './bar';\n-export{ compact } from './compact';\n-export\t{ tabbed } from './tabbed';\n-export/* list */{ commented } from './commented';\n-export/* star */* from './star';\n-export/* assignment */= legacy;\n+export * from './baz';\n export const a = 1;\n";

    let public = signal::analyze_js_ts_public_api_diff(&[patch.to_owned()]);
    // Row order is not part of either artifact's contract.
    let mut removed: Vec<_> = public
        .removed
        .iter()
        .map(|finding| finding.signature.as_str())
        .collect();
    removed.sort_unstable();
    let added: Vec<_> = public
        .added
        .iter()
        .map(|finding| finding.signature.as_str())
        .collect();
    let mut expected_removed = [
        "export * from './bar';",
        "export\t{ tabbed } from './tabbed';",
        "export { foo } from './foo';",
        "export{ compact } from './compact';",
        "export/* assignment */= legacy;",
        "export/* list */{ commented } from './commented';",
        "export/* star */* from './star';",
    ];
    expected_removed.sort_unstable();
    assert_eq!(removed, expected_removed);
    assert_eq!(added, ["export * from './baz';"]);
    assert!(public.changed.is_empty(), "{:?}", public.changed);

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch.to_owned()]);
    let mut removed: Vec<_> = breaking
        .iter()
        .filter(|finding| matches!(finding.kind, BreakingKind::RemovedSymbol { .. }))
        .map(|finding| finding.line.as_str())
        .collect();
    removed.sort_unstable();
    assert_eq!(removed, expected_removed);
}

/// The export lines of the vbl-190 review: two inventories whose arrow
/// functions went from a block body to an expression body (the implementation
/// changed, the exported contract did not), next to real API changes in the
/// shared utilities module.
const REFORMATTED_ARROW_EXPORTS_PATCH: &str = r#"diff --git a/scripts/component-manifest/inventory.mjs b/scripts/component-manifest/inventory.mjs
index 232449e..fd26d1f 100644
--- a/scripts/component-manifest/inventory.mjs
+++ b/scripts/component-manifest/inventory.mjs
@@ -22,11 +24,9 @@ const EXCLUDED = [
 export const isTrackedSource = (file) =>
   /^src\/.+\.(ts|tsx)$/.test(file) && !EXCLUDED.some((pattern) => pattern.test(file));

-/** Every tracked source on disk, repo-relative and forward-slashed. */
-export const listTrackedSources = async (cwd) => {
-  const files = await glob(SOURCE_GLOB, { cwd, nodir: true });
-  return files.map((file) => file.replace(/\\/g, '/')).filter(isTrackedSource);
-};
+/** Every tracked source in the git index, repo-relative and forward-slashed. */
+export const listTrackedSources = async (cwd) =>
+  listIndexPaths(cwd).filter(isTrackedSource);
diff --git a/scripts/manifest-utils.mjs b/scripts/manifest-utils.mjs
index 1a2b3c4..5d6e7f8 100644
--- a/scripts/manifest-utils.mjs
+++ b/scripts/manifest-utils.mjs
@@ -68,5 +68,7 @@ export const sortByPath = (a, b) => a.path.localeCompare(b.path);
-export const filterGitignored = (files, cwd) => {
+export const listIndexPaths = (cwd) => Array.from(listIndexEntries(cwd).keys());
+export const readIndexBlob = (cwd, path) => readIndexBlobs(cwd, [path]).get(path) ?? null;
+export const readIndexBlobs = (cwd, paths) => {
diff --git a/scripts/tauri-manifest/inventory.mjs b/scripts/tauri-manifest/inventory.mjs
index 9a8b7c6..6d5e4f3 100644
--- a/scripts/tauri-manifest/inventory.mjs
+++ b/scripts/tauri-manifest/inventory.mjs
@@ -8,15 +8,15 @@ import { glob } from 'glob';
-export const listTrackedModules = async (cwd) => {
+export const listTrackedModules = async (cwd) =>
"#;

#[test]
fn a_reformatted_js_export_is_not_reported_as_removed_and_added() {
    let patch = REFORMATTED_ARROW_EXPORTS_PATCH.to_owned();

    let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
    let names = |findings: &[signal::ApiFinding]| {
        findings
            .iter()
            .map(|finding| {
                let export = finding.signature.split('=').next().unwrap_or_default();
                (finding.file.clone(), export.trim().to_owned())
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&public.added),
        [
            ("scripts/manifest-utils.mjs", "export const listIndexPaths"),
            ("scripts/manifest-utils.mjs", "export const readIndexBlob"),
            ("scripts/manifest-utils.mjs", "export const readIndexBlobs"),
        ]
        .map(|(file, export)| (file.to_owned(), export.to_owned()))
    );
    assert_eq!(
        names(&public.removed),
        [(
            "scripts/manifest-utils.mjs".to_owned(),
            "export const filterGitignored".to_owned()
        )]
    );
    assert!(public.changed.is_empty(), "{:?}", public.changed);

    // The breaking view agrees: only the export that really went away.
    let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
    let reported = breaking
        .iter()
        .map(|finding| match &finding.kind {
            BreakingKind::RemovedSymbol { .. } => format!("removed {}", finding.line),
            BreakingKind::ChangedSignature { before, after } => {
                format!("changed {before} -> {after}")
            }
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reported,
        ["removed export const filterGitignored = (files, cwd) => {"]
    );
}

#[test]
fn a_js_export_whose_parameters_changed_is_still_a_signature_change() {
    let patch = "diff --git a/scripts/inventory.mjs b/scripts/inventory.mjs\n--- a/scripts/inventory.mjs\n+++ b/scripts/inventory.mjs\n@@ -1 +1 @@\n-export const listTrackedSources = async (cwd) => {\n+export const listTrackedSources = async (cwd, options) =>\n".to_owned();

    let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
    assert!(public.added.is_empty() && public.removed.is_empty());
    assert_eq!(public.changed.len(), 1);
    assert_eq!(
        public.changed[0].before,
        "export const listTrackedSources = async (cwd) => {"
    );
    assert_eq!(
        public.changed[0].after,
        "export const listTrackedSources = async (cwd, options) =>"
    );

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
    assert_eq!(breaking.len(), 1, "{breaking:?}");
    assert!(matches!(
        &breaking[0].kind,
        BreakingKind::ChangedSignature { after, .. } if after.contains("options")
    ));
}

#[test]
fn a_js_export_moved_to_another_module_is_not_paired_away() {
    // Importers of the old module break, so a move stays a removal there.
    let patch = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +0,0 @@\n-export function shared(value: string) {\ndiff --git a/src/b.ts b/src/b.ts\n--- a/src/b.ts\n+++ b/src/b.ts\n@@ -0,0 +1 @@\n+export function shared(value: string) {\n".to_owned();

    let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
    assert_eq!(public.removed.len(), 1);
    assert_eq!(public.removed[0].file, "src/a.ts");
    assert_eq!(public.added.len(), 1);
    assert_eq!(public.added[0].file, "src/b.ts");
    assert!(public.changed.is_empty());

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
    assert!(breaking.iter().any(|finding| {
        finding.file == "src/a.ts" && matches!(finding.kind, BreakingKind::RemovedSymbol { .. })
    }));
}

#[test]
fn a_js_export_reformatted_in_a_renamed_module_stays_removed_from_the_old_path() {
    // A modified rename, as Git emits it: one section whose removed lines are
    // the old module's and whose added lines are the new module's. Importers
    // of `src/old.ts` break even though the export text barely changed.
    let patch = "diff --git a/src/old.ts b/src/new.ts\nsimilarity index 80%\nrename from src/old.ts\nrename to src/new.ts\nindex 1111111..2222222 100644\n--- a/src/old.ts\n+++ b/src/new.ts\n@@ -1,2 +1,2 @@\n-export const load = (path) => {\n+export const load = (path) =>\n export const keep = 1;\n".to_owned();

    let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
    assert_eq!(public.removed.len(), 1, "{public:?}");
    assert_eq!(public.removed[0].file, "src/old.ts");
    assert_eq!(public.added.len(), 1, "{public:?}");
    assert_eq!(public.added[0].file, "src/new.ts");
    assert!(public.changed.is_empty(), "{:?}", public.changed);

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
    assert_eq!(breaking.len(), 1, "{breaking:?}");
    assert_eq!(breaking[0].file, "src/old.ts");
    assert!(matches!(
        breaking[0].kind,
        BreakingKind::RemovedSymbol { .. }
    ));
}

#[test]
fn a_js_export_moved_between_namespaces_is_not_paired_away() {
    // Consumers of `A.value` break when the line moves to `namespace B`,
    // although the line itself is unchanged.
    let patch = "diff --git a/src/ns.ts b/src/ns.ts\n--- a/src/ns.ts\n+++ b/src/ns.ts\n@@ -1,6 +1,6 @@\n export namespace A {\n-  export const value = 1;\n }\n export namespace B {\n+  export const value = 1;\n }\n".to_owned();

    let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
    assert_eq!(public.removed.len(), 1, "{public:?}");
    assert_eq!(public.added.len(), 1, "{public:?}");
    assert!(public.changed.is_empty(), "{:?}", public.changed);

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
    assert!(
        breaking.iter().any(|finding| {
            finding.line == "export const value = 1;"
                && matches!(finding.kind, BreakingKind::RemovedSymbol { .. })
        }),
        "{breaking:?}"
    );
}

#[test]
fn one_line_js_class_members_and_ambient_return_types_are_contract() {
    // A method renamed on a one-line class, and an ambient object return type
    // changed without a `;`: both are changes importers see.
    let patch = "diff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1,2 +1,2 @@\n-export class Client { oldMethod() {} }\n-export declare function load(): { old: string }\n+export class Client { newMethod() {} }\n+export declare function load(): { new: string }\n".to_owned();

    // Both artifacts report both: the `export declare function` form reaches
    // the public API pairing too.
    let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
    assert!(public.added.is_empty() && public.removed.is_empty());
    assert_eq!(
        public
            .changed
            .iter()
            .map(|change| change.after.as_str())
            .collect::<Vec<_>>(),
        [
            "export class Client { newMethod() {} }",
            "export declare function load(): { new: string }"
        ],
        "{:?}",
        public.changed
    );

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
    let changed = breaking
        .iter()
        .filter_map(|finding| match &finding.kind {
            BreakingKind::ChangedSignature { after, .. } => Some(after.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        changed,
        [
            "export class Client { newMethod() {} }",
            "export declare function load(): { new: string }"
        ],
        "{breaking:?}"
    );
}

#[test]
fn one_line_js_implementation_and_comment_rewrites_are_not_api_changes() {
    let patch = "diff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1,2 +1,2 @@\n-export class Client { method() { return 1; } }\n-export const HALF = function () {} / 2; // old\n+export class Client { method() { return 2; } }\n+export const HALF = function () {} / 2; // new\n".to_owned();

    let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
    assert!(public.added.is_empty(), "{:?}", public.added);
    assert!(public.removed.is_empty(), "{:?}", public.removed);
    assert!(public.changed.is_empty(), "{:?}", public.changed);

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
    assert!(breaking.is_empty(), "{breaking:?}");
}

#[test]
fn a_binding_dropped_after_an_arrow_declarator_is_not_paired_away() {
    // `legacy` is exported by the same declaration as `handler`: dropping it
    // is a change importers see, although `handler`'s arrow is unchanged.
    let patch = "diff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1 +1 @@\n-export const handler = (x) => x, legacy = 1;\n+export const handler = (x) => x;\n".to_owned();

    let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
    assert_eq!(public.changed.len(), 1, "{:?}", public.changed);

    let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
    assert!(
        breaking.iter().any(|finding| matches!(
            &finding.kind,
            BreakingKind::ChangedSignature { after, .. } if after == "export const handler = (x) => x;"
        )),
        "{breaking:?}"
    );
}

#[test]
fn a_comment_after_dividing_an_object_literal_is_not_contract() {
    let patch = "diff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1 +1 @@\n-export const VALUE = {} / 2; // old\n+export const VALUE = {} / 2; // new\n".to_owned();

    let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
    assert!(
        public.changed.is_empty() && public.added.is_empty() && public.removed.is_empty(),
        "{:?}",
        public.changed
    );
    let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
    assert!(breaking.is_empty(), "{breaking:?}");
}

/// A changed export line whose change the pairing must still report, in both
/// the public API and the breaking-change view.
fn assert_js_ts_export_changed(file: &str, before: &str, after: &str) {
    let patch = format!(
        "diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n@@ -1 +1 @@\n-{before}\n+{after}\n"
    );
    let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
    assert_eq!(public.changed.len(), 1, "{:?}", public.changed);
    let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
    assert!(
        breaking.iter().any(|finding| matches!(
            &finding.kind,
            BreakingKind::ChangedSignature { after: reported, .. } if reported == after
        )),
        "{breaking:?}"
    );
}

/// A re-emitted export line the pairing must leave out of both views.
fn assert_js_ts_export_reemitted(file: &str, before: &str, after: &str) {
    let patch = format!(
        "diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n@@ -1 +1 @@\n-{before}\n+{after}\n"
    );
    let public = signal::analyze_js_ts_public_api_diff(std::slice::from_ref(&patch));
    assert!(
        public.changed.is_empty() && public.added.is_empty() && public.removed.is_empty(),
        "{:?}",
        public.changed
    );
    let breaking = signal::analyze_js_ts_breaking_changes(&[patch]);
    assert!(breaking.is_empty(), "{breaking:?}");
}

#[test]
fn a_template_nested_in_an_interpolation_is_contract() {
    // The inner template's backticks do not close the outer one, so its `=>`
    // is no arrow to cut the contract at.
    assert_js_ts_export_changed(
        "src/api.ts",
        "export const T = `outer ${`=>old`}`;",
        "export const T = `outer ${`=>new`}`;",
    );
}

#[test]
fn jsx_text_is_contract_where_jsx_may_be_written() {
    // The `//` of a URL in JSX text opens no comment.
    assert_js_ts_export_changed(
        "src/view.tsx",
        "export const footer = <p>See https://a.com</p>;",
        "export const footer = <p>See https://b.com</p>;",
    );
}

#[test]
fn a_comment_after_a_postfix_update_and_a_division_is_not_contract() {
    assert_js_ts_export_reemitted(
        "src/api.ts",
        "export const NEXT = i++ / 2; // old",
        "export const NEXT = i++ / 2; // new",
    );
}

#[test]
fn a_grouped_arrow_initializer_is_paired_as_the_arrow() {
    assert_js_ts_export_reemitted(
        "src/api.ts",
        "export const f = ((x) => x);",
        "export const f = (x) => {",
    );
}

#[test]
fn a_bare_export_default_line_is_still_an_export() {
    // `export default` with its value on the next line has no trailing space.
    let removed = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1,2 +1 @@\n-export default\n-  createStore();\n+const unused = 1;\n".to_owned();
    let breaking = signal::analyze_js_ts_breaking_changes(&[removed]);
    assert!(
        breaking.iter().any(|finding| {
            finding.line == "export default"
                && matches!(finding.kind, BreakingKind::RemovedSymbol { .. })
        }),
        "{breaking:?}"
    );

    let rewritten = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1,2 +1,2 @@\n-export default\n-  createStore();\n+export default\n+  createStore({ strict: true });\n".to_owned();
    let breaking = signal::analyze_js_ts_breaking_changes(&[rewritten]);
    assert!(breaking.is_empty(), "{breaking:?}");
}

#[test]
fn js_add_delete_sections_keep_the_correct_legacy_side() {
    let added = "diff --git a/src/new.ts b/src/new.ts\nnew file mode 100644\n--- /dev/null\n+++ b/src/new.ts\n@@ -0,0 +1 @@\n+export function added_js() {}\n";
    let deleted = "diff --git a/src/old.ts b/src/old.ts\ndeleted file mode 100644\n--- a/src/old.ts\n+++ /dev/null\n@@ -1 +0,0 @@\n-export function removed_js() {}\n";

    let public = signal::analyze_js_ts_public_api_diff(&[added.to_owned(), deleted.to_owned()]);
    assert!(
        public
            .added
            .iter()
            .any(|finding| finding.signature.contains("added_js"))
    );
    assert!(
        public
            .removed
            .iter()
            .any(|finding| finding.signature.contains("removed_js"))
    );

    let breaking = signal::analyze_js_ts_breaking_changes(&[added.to_owned(), deleted.to_owned()]);
    assert!(breaking.iter().any(|finding| {
        finding.file == "src/old.ts"
            && finding.line.contains("removed_js")
            && matches!(finding.kind, BreakingKind::RemovedSymbol { .. })
    }));
    assert!(
        breaking
            .iter()
            .all(|finding| !finding.line.contains("added_js"))
    );
}

#[test]
fn rust_env_signal_is_preserved_without_emitting_rust_api_facts() {
    let patch = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1,2 @@\n-pub fn old() {}\n+pub fn new() {}\n+// REQUIRED_ENV MY_DATABASE_URL=postgres://localhost\n";
    let findings = signal::analyze_rust_env_requirements(&[patch.to_owned()]);
    assert_eq!(findings.len(), 1);
    assert!(matches!(
        &findings[0].kind,
        BreakingKind::NewEnvRequirement { variable } if variable == "MY_DATABASE_URL"
    ));
    assert!(findings.iter().all(|finding| !matches!(
        finding.kind,
        BreakingKind::RemovedSymbol { .. }
            | BreakingKind::ChangedSignature { .. }
            | BreakingKind::RelocatedSymbol { .. }
    )));
}

macro_rules! generate_merge_gate_test {
    ($dir:expr, $config:expr, $checks:expr, $heuristics:expr, $inline:expr, $breaking:expr, $coverage:expr, $skipped_checks:expr, $resolved_target:expr, $resolved_bases:expr $(,)?) => {
        generate_merge_gate(MergeGateInput {
            dir: $dir,
            config: $config,
            // Nothing recorded: these packs replay no stored result, so no gate
            // row can carry a stale-cache caveat.
            ledger: &crate::ledger::TaskLedger::new(),
            scope: None,
            checks: $checks,
            heuristics: $heuristics,
            inline: $inline,
            breaking: $breaking,
            rust_api_delta: None,
            coverage: $coverage,
            diffs: &[],
            skipped_checks: $skipped_checks,
            resolved_target: $resolved_target,
            resolved_bases: $resolved_bases,
            clean_comparison: CleanComparison::for_test(true, true),
            snapshot_integrity: None,
        })
    };
}

macro_rules! generate_run_json_test {
    ($dir:expr, $artifacts_root:expr, $config:expr, $checks:expr, $heuristics:expr, $resolved_target:expr, $resolved_bases:expr, ($run_started_at:expr, $total_duration_secs:expr), $stage_timings:expr, $context_artifacts:expr, $context_command_timings:expr, $regression:expr $(,)?) => {
        generate_run_json_test!(
            $dir,
            $artifacts_root,
            $config,
            $checks,
            $heuristics,
            $resolved_target,
            $resolved_bases,
            ($run_started_at, $total_duration_secs),
            $stage_timings,
            $context_artifacts,
            $context_command_timings,
            $regression,
            &crate::ledger::TaskLedger::new(),
        )
    };
    ($dir:expr, $artifacts_root:expr, $config:expr, $checks:expr, $heuristics:expr, $resolved_target:expr, $resolved_bases:expr, ($run_started_at:expr, $total_duration_secs:expr), $stage_timings:expr, $context_artifacts:expr, $context_command_timings:expr, $regression:expr, $ledger:expr $(,)?) => {
        generate_run_json(RunJsonInput {
            ledger: $ledger,
            scope: None,
            dir: $dir,
            artifacts_root: $artifacts_root,
            config: $config,
            checks: $checks,
            skipped_checks: &[],
            heuristics: $heuristics,
            resolved_target: $resolved_target,
            resolved_bases: $resolved_bases,
            review_range: None,
            run_started_at: $run_started_at,
            total_duration_secs: $total_duration_secs,
            stage_timings: $stage_timings,
            context_artifacts: $context_artifacts,
            context_command_timings: $context_command_timings,
            regression: $regression,
            coverage_history: None,
        })
    };
}

fn create_test_config(policy: PolicyConfig) -> Config {
    test_config_builder()
        .target(Some("feature/security-gate"))
        .bases(&["main"])
        .profile(test_rust_profile(true))
        .execution_mode(ExecutionMode::Standard)
        .run_tests(true)
        .run_lint(true)
        .do_fetch(false)
        .use_cache(false)
        .create_zip(false)
        .policy(policy)
        .build()
}

fn run_git_fixture(repo: &Path, args: &[&str]) {
    let status = git_cmd()
        .args(args)
        .current_dir(repo)
        .status()
        .expect("git command");
    assert!(status.success(), "git {args:?} failed with {status}");
}

fn write_commit_fixture(repo: &Path, name: &str, body: &str) -> String {
    fs::write(repo.join(name), body).expect("write fixture");
    run_git_fixture(repo, &["add", name]);
    run_git_fixture(
        repo,
        &[
            "-c",
            "user.name=prview test",
            "-c",
            "user.email=prview@example.test",
            "commit",
            "-m",
            name,
        ],
    );
    let output = git_cmd()
        .args(["rev-parse", "HEAD"])
        .current_dir(repo)
        .output()
        .expect("rev-parse");
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .expect("utf8 rev-parse")
        .trim()
        .to_string()
}

fn init_advanced_base_fixture() -> (tempfile::TempDir, String, String) {
    init_advanced_base_fixture_inner(true)
}

/// The shared base fixture, with or without a committed `Cargo.lock`.
///
/// Cargo audit's provenance proof asks the target COMMIT whether a lockfile
/// exists there, so a fixture that asserts `pre-existing: Cargo.lock unchanged
/// by this PR` has to actually HAVE that file — otherwise it pins a sentence
/// about a world the pack never describes. The manifest and lock are committed
/// before the branch point, so every diff in this fixture stays source-only.
fn init_advanced_base_fixture_inner(with_lock: bool) -> (tempfile::TempDir, String, String) {
    let tmp = tempfile::tempdir().expect("tempdir");
    run_git_fixture(tmp.path(), &["init", "-q", "-b", "main"]);
    if with_lock {
        write_commit_fixture(
            tmp.path(),
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_commit_fixture(
            tmp.path(),
            "Cargo.lock",
            "version = 3\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        );
    }
    let merge_base = write_commit_fixture(tmp.path(), "own.rs", "pub fn own() -> u8 { 1 }\n");
    run_git_fixture(tmp.path(), &["checkout", "-q", "-b", "feature"]);
    let target = write_commit_fixture(tmp.path(), "own.rs", "pub fn own() -> u8 { 2 }\n");
    run_git_fixture(tmp.path(), &["checkout", "-q", "main"]);
    let _advance_one = write_commit_fixture(
        tmp.path(),
        "unrelated.rs",
        "pub fn unrelated_one() -> u8 { 1 }\n",
    );
    let _advance_two = write_commit_fixture(
        tmp.path(),
        "unrelated.rs",
        "pub fn unrelated_one() -> u8 { 1 }\npub fn unrelated_two() -> u8 { 2 }\n",
    );
    run_git_fixture(tmp.path(), &["checkout", "-q", "feature"]);
    (tmp, merge_base, target)
}

#[tokio::test]
async fn artifact_pipeline_diffs_from_merge_base_when_base_advanced() {
    let (repo_tmp, merge_base, _target) = init_advanced_base_fixture();
    let output_tmp = tempfile::tempdir().expect("output tempdir");
    let output_dir = output_tmp.path().join("pack");

    let mut config = test_config_builder()
        .repo_root(repo_tmp.path())
        .target(Some("feature"))
        .bases(&["main"])
        .profile(test_generic_profile())
        .execution_mode(ExecutionMode::Standard)
        .run_tests(false)
        .run_lint(false)
        .do_fetch(false)
        .use_cache(false)
        .create_zip(false)
        .build();
    config.run_bundle = false;
    config.run_security = false;
    config.skip_security = true;
    config.run_heuristics = false;
    config.create_dashboard = false;
    config.quiet = true;
    config.output_dir = Some(output_dir.clone());

    let app = crate::App::from_config(config).expect("app");
    let report = app.run().await.expect("run prview");
    assert_eq!(report.artifacts_dir, output_dir);

    let full_patch =
        fs::read_to_string(output_dir.join("10_diff/full.patch")).expect("read full.patch");
    assert!(
        full_patch.contains("own.rs"),
        "target-owned change must be present:\n{full_patch}"
    );
    assert!(
        !full_patch.contains("unrelated.rs"),
        "advanced base-only file must not leak into three-dot diff:\n{full_patch}"
    );

    let raw_report = fs::read_to_string(output_dir.join("report.json")).expect("read report.json");
    let report_json: serde_json::Value =
        serde_json::from_str(&raw_report).expect("parse report.json");
    assert_eq!(
        report_json["meta"]["range"]["merge_base"].as_str(),
        Some(merge_base.as_str())
    );
    assert_eq!(report_json["meta"]["range"]["base"].as_str(), Some("main"));
    assert_eq!(
        report_json["meta"]["range"]["head"].as_str(),
        Some("feature")
    );
    assert_eq!(
        report_json["diff"]["stats"]["files_changed"].as_u64(),
        Some(1)
    );

    let repo = Repository::open(repo_tmp.path()).expect("open repo");
    let resolved_target = repo
        .resolve_target(&app.config)
        .expect("resolve target after run");
    let resolved_bases = repo
        .resolve_bases(&app.config)
        .expect("resolve bases after run");
    let diff_bases = repo.resolve_diff_bases(&app.config, &resolved_target, &resolved_bases);
    assert_eq!(
        diff_bases.first().map(|base| base.commit_id.as_str()),
        Some(merge_base.as_str())
    );
}

fn sample_cargo_audit_output() -> String {
    r#"{
  "vulnerabilities": {
    "found": true,
    "count": 2,
    "list": [
      {
        "advisory": {
          "id": "RUSTSEC-2024-0001",
          "title": "Unsound transmute in example crate",
          "url": "https://rustsec.org/advisories/RUSTSEC-2024-0001",
          "cvss": {
            "score": 9.8
          }
        },
        "package": {
          "name": "example-crate",
          "version": "0.3.1"
        },
        "versions": {
          "patched": [">=0.3.2"]
        }
      },
      {
        "advisory": {
          "id": "RUSTSEC-2024-0002",
          "title": "Denial of service in helper crate",
          "url": "https://rustsec.org/advisories/RUSTSEC-2024-0002",
          "cvss": {
            "score": 5.4
          }
        },
        "package": {
          "name": "helper-crate",
          "version": "1.4.0"
        },
        "versions": {
          "patched": [">=1.4.1"]
        }
      }
    ]
  }
}
warning: advisory database is 3 days old
"#
    .to_string()
}

fn sample_cargo_tree_output() -> &'static str {
    r#"rmcp-memex v0.1.0 (/workspace/rmcp-memex)
├── example-crate v0.3.1
├── tonic v0.12.3
│   └── example-crate v0.3.1
└── helper-crate v1.4.0
"#
}

#[test]
fn infer_batch_theme_prefers_search_keywords() {
    let batch = vec![
        CommitInfo {
            id: "1".into(),
            short_id: "1111111".into(),
            author: "Test Author".into(),
            email: "m@example.com".into(),
            date: "2026-03-08".into(),
            message: "feat(search): add hybrid query routing".into(),
        },
        CommitInfo {
            id: "2".into(),
            short_id: "2222222".into(),
            author: "Test Author".into(),
            email: "m@example.com".into(),
            date: "2026-03-08".into(),
            message: "refactor(index): improve bm25 ranking".into(),
        },
    ];

    assert_eq!(infer_batch_theme(&batch, &[]), "search infrastructure");
}

#[test]
fn prv3_identical_hooks_prefixes_derive_topics_from_changed_files() {
    let hooks_batch = vec![
        CommitInfo {
            id: "1".into(),
            short_id: "1111111".into(),
            author: "Test Author".into(),
            email: "m@example.com".into(),
            date: "2026-12-18".into(),
            message: "[claude/implement] fix(hooks): stabilize capture state".into(),
        },
        CommitInfo {
            id: "2".into(),
            short_id: "2222222".into(),
            author: "Test Author".into(),
            email: "m@example.com".into(),
            date: "2026-12-18".into(),
            message: "feat(hooks): add retry timer".into(),
        },
    ];

    // Production source files under src/hooks/ must NOT be mislabeled as "docs and tooling".
    let code_stats = vec![
        ("src/hooks/useAuth.ts".to_string(), 42, 8),
        ("src/hooks/useSession.ts".to_string(), 30, 5),
    ];
    assert_eq!(
        infer_batch_theme(&hooks_batch, &code_stats),
        "core and application code"
    );

    // Domain-specific code gets its domain topic regardless of the (hooks) prefix.
    let search_stats = vec![
        ("src/search/bm25.rs".to_string(), 60, 12),
        ("src/search/query.rs".to_string(), 25, 4),
    ];
    assert_eq!(
        infer_batch_theme(&hooks_batch, &search_stats),
        "search infrastructure"
    );

    // Test files get "tests and validation".
    let test_stats = vec![
        ("tests/hooks_test.rs".to_string(), 55, 0),
        ("tests/session.test.ts".to_string(), 40, 10),
    ];
    assert_eq!(
        infer_batch_theme(&hooks_batch, &test_stats),
        "tests and validation"
    );

    // Genuine docs / CI / git-hooks files get "docs and tooling".
    let docs_stats = vec![
        ("docs/hooks.md".to_string(), 45, 5),
        (".github/workflows/ci.yml".to_string(), 20, 2),
    ];
    assert_eq!(
        infer_batch_theme(&hooks_batch, &docs_stats),
        "docs and tooling"
    );

    // Spanning production code, tests, and docs signals a mixed topic.
    let mixed_stats = vec![
        ("src/hooks/useAuth.ts".to_string(), 40, 10),
        ("tests/hooks_test.rs".to_string(), 45, 5),
        ("docs/hooks.md".to_string(), 35, 5),
    ];
    assert_eq!(
        infer_batch_theme(&hooks_batch, &mixed_stats),
        "mixed changes"
    );

    // Even with no file stats, "(hooks)" in the prefix must not vote for "docs and tooling".
    assert_eq!(infer_batch_theme(&hooks_batch, &[]), "mixed changes");
}

#[test]
fn infer_batch_theme_does_not_let_single_commit_keyword_hijack_multi_commit_batch() {
    let batch_with_one_accidental_keyword: Vec<CommitInfo> = [
        "fix(core): stabilize retry backoff",
        "refactor(core): tighten state transitions",
        "fix(core): guard shutdown cleanup",
        "refactor(core): normalize default options",
        "fix(core): rename internal panel view helper",
    ]
    .iter()
    .enumerate()
    .map(|(idx, msg)| CommitInfo {
        id: format!("{idx}"),
        short_id: format!("100000{idx}"),
        author: "Test Author".into(),
        email: "m@example.com".into(),
        date: "2026-12-19".into(),
        message: (*msg).into(),
    })
    .collect();

    let generic_code_stats = vec![
        ("src/core/engine.rs".to_string(), 40, 10),
        ("src/core/state.rs".to_string(), 30, 5),
    ];

    // 1 of 5 commits mentioning "panel"/"view" must not override a CoreAndApplicationCode batch.
    assert_eq!(
        infer_batch_theme(&batch_with_one_accidental_keyword, &generic_code_stats),
        "core and application code"
    );
    // Nor should 1 of 5 commits hijack an empty-diff fallback batch.
    assert_eq!(
        infer_batch_theme(&batch_with_one_accidental_keyword, &[]),
        "mixed changes"
    );

    // 2 of 5 commits (40% < 60%) with the same topic still must not hijack the whole batch.
    let mut two_of_five = batch_with_one_accidental_keyword;
    two_of_five[3].message = "fix(core): adjust layout margin".into();
    assert_eq!(
        infer_batch_theme(&two_of_five, &generic_code_stats),
        "core and application code"
    );
    assert_eq!(infer_batch_theme(&two_of_five, &[]), "mixed changes");
}

#[test]
fn infer_batch_theme_refines_consistent_batch_and_single_commit_descriptions() {
    let cohesive_batch: Vec<CommitInfo> = [
        "feat(core): add sqlite persistence layer",
        "fix(core): harden database transaction retry",
        "refactor(core): simplify cache invalidation",
        "chore(core): clean up helper naming",
        "fix(core): tighten error propagation",
    ]
    .iter()
    .enumerate()
    .map(|(idx, msg)| CommitInfo {
        id: format!("{idx}"),
        short_id: format!("200000{idx}"),
        author: "Test Author".into(),
        email: "m@example.com".into(),
        date: "2026-12-19".into(),
        message: (*msg).into(),
    })
    .collect();

    let generic_code_stats = vec![
        ("src/core/engine.rs".to_string(), 45, 12),
        ("src/core/state.rs".to_string(), 20, 4),
    ];

    // 3 of 5 commits (60%, >= 2 commits) consistently describe storage/persistence.
    assert_eq!(
        infer_batch_theme(&cohesive_batch, &generic_code_stats),
        "storage and persistence"
    );
    assert_eq!(
        infer_batch_theme(&cohesive_batch, &[]),
        "storage and persistence"
    );

    // A single-commit batch with a clear domain description still refines cleanly.
    let single_commit = vec![cohesive_batch[0].clone()];
    assert_eq!(
        infer_batch_theme(&single_commit, &generic_code_stats),
        "storage and persistence"
    );
    assert_eq!(
        infer_batch_theme(&single_commit, &[]),
        "storage and persistence"
    );

    // A single-commit batch with competing tied domain keywords does not pick an arbitrary winner.
    let tied_single = vec![CommitInfo {
        id: "9".into(),
        short_id: "9999999".into(),
        author: "Test Author".into(),
        email: "m@example.com".into(),
        date: "2026-12-19".into(),
        message: "feat(core): wire search panel".into(),
    }];
    assert_eq!(
        infer_batch_theme(&tied_single, &generic_code_stats),
        "core and application code"
    );
    assert_eq!(infer_batch_theme(&tied_single, &[]), "mixed changes");
}

#[test]
fn infer_batch_theme_caps_lockfile_weight_so_code_topic_wins() {
    let neutral_batch = vec![CommitInfo {
        id: "1".into(),
        short_id: "3000001".into(),
        author: "Test Author".into(),
        email: "m@example.com".into(),
        date: "2026-12-19".into(),
        message: "chore: refresh dependencies alongside change".into(),
    }];

    // Real code file churn = 40 -> weight = 2; Cargo.lock churn = 3500 -> capped to weight = 1.
    // 2 / (2 + 1) = 66.7% >= 60% -> search infrastructure wins (would fail if lockfile weight >= 2).
    let cargo_lock_stats = vec![
        ("Cargo.lock".to_string(), 2000, 1500),
        ("src/search/bm25.rs".to_string(), 30, 10),
    ];
    assert_eq!(
        infer_batch_theme(&neutral_batch, &cargo_lock_stats),
        "search infrastructure"
    );

    // Same cap holds for package-lock.json against UI source changes.
    let npm_lock_stats = vec![
        ("package-lock.json".to_string(), 5000, 3000),
        ("src/ui/dashboard.tsx".to_string(), 30, 10),
    ];
    assert_eq!(
        infer_batch_theme(&neutral_batch, &npm_lock_stats),
        "ui and tui polish"
    );

    // A lockfile-only batch still classifies as dependencies and security (weight = 1, not 0).
    let lock_only_stats = vec![("Cargo.lock".to_string(), 500, 400)];
    assert_eq!(
        infer_batch_theme(&neutral_batch, &lock_only_stats),
        "dependencies and security"
    );
}

#[test]
fn prv3_batched_commits_derive_content_topics_and_preserve_order_and_patches_on_rerun() {
    let repo_dir = tempfile::tempdir().expect("repo tempdir");
    let raw = git2::Repository::init(repo_dir.path()).expect("init local fixture");
    let sig = git2::Signature::now("Fixture", "fixture@example.test").expect("signature");
    let mut parent_id = None;
    let mut commits = Vec::new();

    // Create 15 commits (3 batches of 5), all sharing "(hooks)" in their commit prefix.
    for i in 0..15 {
        let (path, body, title) = match i {
            // Batch 1 (0..5): production code
            0..=4 => (
                format!("src/hooks/module_{i}.rs"),
                format!("pub fn hook_step_{i}() -> usize {{ {i} }}\n"),
                format!("fix(hooks): refine production module {i}"),
            ),
            // Batch 2 (5..10): tests only
            5..=9 => (
                format!("tests/hooks_case_{i}_test.rs"),
                format!("#[test]\nfn test_hook_{i}() {{ assert_eq!({i}, {i}); }}\n"),
                format!("feat(hooks): add regression case {i}"),
            ),
            // Batch 3 (10..15): mixed code, tests, docs, and dependency manifest
            10..=11 => (
                format!("src/hooks/handler_{i}.rs"),
                format!("pub fn handle_{i}() {{}}\n"),
                format!("feat(hooks): wire handler {i}"),
            ),
            12..=13 => (
                format!("tests/handler_{i}_test.rs"),
                format!("#[test]\nfn verify_{i}() {{}}\n"),
                format!("fix(hooks): cover handler {i}"),
            ),
            _ => (
                "docs/hooks-architecture.md".to_string(),
                format!("# Hooks Architecture\n\nUpdated in commit {i}.\n"),
                format!("feat(hooks): document architecture {i}"),
            ),
        };

        let full_path = repo_dir.path().join(&path);
        if let Some(parent_dir) = full_path.parent() {
            std::fs::create_dir_all(parent_dir).expect("mkdir");
        }
        std::fs::write(&full_path, body.as_bytes()).expect("write fixture file");
        let mut index = raw.index().expect("index");
        index
            .add_path(std::path::Path::new(&path))
            .expect("add path");
        index.write().expect("write index");
        let tree_oid = index.write_tree().expect("write tree");
        let tree = raw.find_tree(tree_oid).expect("tree");

        let parent = parent_id.map(|id| raw.find_commit(id).expect("parent"));
        let parents: Vec<_> = parent.iter().collect();
        let oid = raw
            .commit(None, &sig, &sig, &title, &tree, &parents)
            .expect("commit");
        parent_id = Some(oid);

        let mut commit = reporting_commit(&title);
        commit.id = oid.to_string();
        commit.short_id = commit.id[..7].to_string();
        commits.push(commit);
    }

    let repo = Repository::open(repo_dir.path()).expect("fixture repository");
    let mut diff = reporting_diff(commits.clone());
    diff.base_commit_id = commits[0].id.clone();
    diff.target_commit_id = commits[commits.len() - 1].id.clone();
    let diffs = [diff];

    let out1 = tempfile::tempdir().expect("output 1");
    let per_commit_1 = out1.path().join("10_diff/per-commit-diffs");
    std::fs::create_dir_all(&per_commit_1).expect("per-commit 1");
    generate_per_commit_diffs(&repo, &per_commit_1, &diffs, false).expect("first batch run");

    let summary_1 = std::fs::read_to_string(per_commit_1.join("00-SUMMARY.md")).expect("summary 1");
    assert!(
        summary_1
            .contains("### Batch 01 (`batch-01.patch`): core and application code — commits 1-5"),
        "batch 1 should be labeled from production code files: {summary_1}"
    );
    assert!(
        summary_1.contains("### Batch 02 (`batch-02.patch`): tests and validation — commits 6-10"),
        "batch 2 should be labeled from test files: {summary_1}"
    );
    assert!(
        summary_1.contains("### Batch 03 (`batch-03.patch`): mixed changes — commits 11-15"),
        "batch 3 should be labeled mixed changes: {summary_1}"
    );
    assert!(
        !summary_1.contains("docs and tooling"),
        "no batch should be labeled docs and tooling purely from (hooks): {summary_1}"
    );

    // Verify commit order and SHAs in batch patches and summary.
    let batch1_1 = std::fs::read_to_string(per_commit_1.join("batch-01.patch")).expect("b1");
    let batch2_1 = std::fs::read_to_string(per_commit_1.join("batch-02.patch")).expect("b2");
    let batch3_1 = std::fs::read_to_string(per_commit_1.join("batch-03.patch")).expect("b3");

    for (batch_idx, (patch_text, chunk)) in
        [batch1_1.as_str(), batch2_1.as_str(), batch3_1.as_str()]
            .iter()
            .zip(commits.chunks(5))
            .enumerate()
    {
        let mut last_pos = 0usize;
        for commit in chunk {
            let marker = format!("## Commit: {} -- {}", commit.short_id, commit.message);
            let pos = patch_text[last_pos..]
                .find(&marker)
                .unwrap_or_else(|| panic!("missing {marker} in batch {}", batch_idx + 1));
            last_pos += pos + marker.len();
        }
    }

    // Re-run batching into a second dir and verify exact commit order, SHAs, and patch contents.
    let out2 = tempfile::tempdir().expect("output 2");
    let per_commit_2 = out2.path().join("10_diff/per-commit-diffs");
    std::fs::create_dir_all(&per_commit_2).expect("per-commit 2");
    generate_per_commit_diffs(&repo, &per_commit_2, &diffs, false).expect("second batch run");

    for name in ["batch-01.patch", "batch-02.patch", "batch-03.patch"] {
        let first = std::fs::read_to_string(per_commit_1.join(name)).expect("read first");
        let second = std::fs::read_to_string(per_commit_2.join(name)).expect("read second");
        assert_eq!(first, second, "{name} must be identical on rerun");
    }

    let summary_2 = std::fs::read_to_string(per_commit_2.join("00-SUMMARY.md")).expect("summary 2");
    let commit_lines = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|line| line.starts_with("- ") || line.starts_with("### Batch "))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        commit_lines(&summary_1),
        commit_lines(&summary_2),
        "summary batches, commit order, and SHAs must match across reruns"
    );
}

#[test]
fn pr70_oversized_cargo_tree_keeps_advisory_without_invented_path() {
    let tmp = tempfile::tempdir().expect("tree fixture");
    let context = tmp.path().join("30_context");
    let summary = tmp.path().join("00_summary");
    std::fs::create_dir_all(&context).unwrap();
    std::fs::create_dir_all(&summary).unwrap();
    let stdout = tmp.path().join("stdout");
    let stderr = tmp.path().join("stderr");
    let tree = format!(
        "workspace v1.0.0\n{}└── example-crate v0.3.1\n",
        "├── rent-04094 v1.0.0\n".repeat(30_000)
    );
    std::fs::write(&stdout, tree).unwrap();
    std::fs::write(&stderr, "").unwrap();
    super::context_artifacts::collect_cmd_output(&stdout, &stderr, &context, "cargo-tree.txt");
    let retained = std::fs::read_to_string(context.join("cargo-tree.txt")).unwrap();
    assert!(retained.contains("middle omitted"));
    let checks = vec![CheckResult {
        name: "Cargo audit".into(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(1),
        output: sample_cargo_audit_output(),
        cached: false,
        provenance: None,
    }];
    generate_failures_summary(&summary, &checks).unwrap();
    let content = std::fs::read_to_string(summary.join("FAILURES_SUMMARY.md")).unwrap();
    assert!(
        content.contains("RUSTSEC-2024-0001"),
        "advisory must remain visible"
    );
    assert!(
        !content.contains("Dependency path:"),
        "incomplete tree invented ancestry: {content}"
    );
    assert!(load_cargo_tree_index(tmp.path()).is_none());
}

#[test]
fn pr70_legacy_prefix_truncated_cargo_tree_is_not_indexed() {
    let tmp = tempfile::tempdir().expect("tree fixture");
    std::fs::create_dir_all(tmp.path().join("30_context")).unwrap();
    std::fs::write(
        tmp.path().join("30_context/cargo-tree.txt"),
        format!(
            "{}\n\n... (truncated, 600000 total bytes)",
            sample_cargo_tree_output()
        ),
    )
    .unwrap();
    assert!(load_cargo_tree_index(tmp.path()).is_none());
}

#[test]
fn pr70_complete_cargo_tree_still_provides_dependency_paths() {
    let tmp = tempfile::tempdir().expect("tree fixture");
    std::fs::create_dir_all(tmp.path().join("30_context")).unwrap();
    std::fs::write(
        tmp.path().join("30_context/cargo-tree.txt"),
        sample_cargo_tree_output(),
    )
    .unwrap();
    let index = load_cargo_tree_index(tmp.path()).expect("complete tree index");
    assert!(
        index
            .paths_by_package
            .get(&("example-crate".into(), "0.3.1".into()))
            .is_some_and(|paths| paths.iter().any(|p| p.starts_with("rmcp-memex v0.1.0")))
    );
}

#[test]
fn cargo_tree_index_extracts_dependency_paths() {
    let index = CargoTreeIndex::from_text(sample_cargo_tree_output());
    let finding = CargoAuditFinding {
        advisory_id: "RUSTSEC-2024-0001".into(),
        package_name: "example-crate".into(),
        package_version: "0.3.1".into(),
        title: "Unsound issue".into(),
        severity: "critical".into(),
        sarif_level: "error",
        patched_versions: Some(">=1.10.2".into()),
        help_url: None,
    };

    let paths = index.paths_for(&finding, 4);
    assert_eq!(paths.len(), 2);
    assert!(paths.iter().any(
            |path| path == "rmcp-memex v0.1.0 (/workspace/rmcp-memex) -> example-crate v0.3.1"
        ));
    assert!(paths.iter().any(|path| {
        path == "rmcp-memex v0.1.0 (/workspace/rmcp-memex) -> tonic v0.12.3 -> example-crate v0.3.1"
    }));
}

#[test]
fn merge_gate_blocks_failed_cargo_audit_in_warn_mode_when_severity_is_block() {
    let mut policy = PolicyConfig {
        mode: PolicyMode::Warn,
        ..PolicyConfig::default()
    };
    policy
        .checks
        .insert("cargo_audit".to_string(), PolicySeverity::Block);

    let config = create_test_config(policy);
    let checks = vec![CheckResult {
        name: "Cargo audit".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(1),
        output: "RUSTSEC-2026-0001".to_string(),
        cached: false,
        provenance: None,
    }];
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "feature/runtime-target".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &checks,
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");

    let cargo_check = gate["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|c| c["id"] == "cargo_audit"))
        .expect("cargo_audit check");

    assert_eq!(cargo_check["class"].as_str(), Some("FAIL"));
    assert_eq!(cargo_check["severity"].as_str(), Some("block"));
    assert_eq!(cargo_check["blocking"].as_bool(), Some(true));
    assert_eq!(gate["target"].as_str(), Some("feature/runtime-target"));
    assert_eq!(gate["bases"], serde_json::json!(["origin/main"]));
    assert_eq!(gate["profile"].as_str(), Some("Rust"));
    assert_eq!(gate["decision"]["allow_merge"].as_bool(), Some(false));

    let blocking_issues = gate["decision"]["blocking_issues"]
        .as_array()
        .expect("blocking issues array");
    assert!(
        blocking_issues
            .iter()
            .any(|item| item.as_str() == Some("Cargo audit (Failed)"))
    );
}

#[test]
fn merge_gate_executed_cargo_check_carries_real_evidence_and_log() {
    // "cargo check" is the case where the policy engine id (cargo_check) and the
    // artifact-writer id (cargo) diverge. An executed check must still resolve
    // to its on-disk result.json and log — never fall through to the "skipped —
    // no artifact generated" placeholder with a null log.
    let config = create_test_config(PolicyConfig::default());
    let checks = vec![CheckResult {
        name: "cargo check".to_string(),
        status: CheckStatus::Passed,
        duration: Duration::from_millis(1500),
        output: "ok".to_string(),
        cached: false,
        provenance: None,
    }];
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "feature/runtime-target".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &checks,
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");

    let entry = gate["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|c| c["name"] == "cargo check"))
        .expect("cargo check gate entry");

    assert_eq!(entry["execution_state"].as_str(), Some("executed"));
    assert_eq!(
        entry["evidence"].as_str(),
        Some("20_quality/cargo.result.json"),
        "executed check must reference its real result artifact, not a placeholder"
    );
    assert_eq!(
        entry["log"].as_str(),
        Some("20_quality/cargo.log"),
        "executed check must reference its real log, not null"
    );
    assert!(
        entry["duration_secs"].as_f64().unwrap_or(0.0) > 0.0,
        "executed check must carry the measured duration"
    );
}

#[test]
fn run_json_reports_explicit_update_mode_without_guessing_from_disabled_checks() {
    let mut config = create_test_config(PolicyConfig::default());
    config.execution_mode = ExecutionMode::Update;

    let resolved_target = ResolvedRef {
        name: "feature/runtime-target".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_run_json_test!(
        tmp.path(),
        tmp.path(),
        &config,
        &[],
        None,
        &resolved_target,
        &resolved_bases,
        ("2026-03-08T12:00:00Z", 1.5),
        &[],
        &[],
        &[],
        None,
    )
    .expect("run json");

    let raw = std::fs::read_to_string(tmp.path().join("RUN.json")).expect("read run json");
    let run: serde_json::Value = serde_json::from_str(&raw).expect("parse run json");

    assert_eq!(run["flags"]["mode"].as_str(), Some("update"));
    assert_eq!(run["flags"]["update"].as_bool(), Some(true));
    assert_eq!(run["flags"]["quick"].as_bool(), Some(false));
    assert_eq!(run["flags"]["deep"].as_bool(), Some(false));
}

/// The run record must say how much of a test suite was executed and why —
/// `RUN.json` is the run's own account of the work it did, and "we ran the
/// tests" without a scope is the sentence this contract exists to qualify.
/// Only the checks that own an ecosystem's test scope carry the object.
#[test]
fn run_json_publishes_the_test_scope_on_the_checks_that_own_one() {
    use crate::checks::scope::{ScopeDecision, ScopeDecisions};

    let config = create_test_config(PolicyConfig::default());
    let resolved_target = ResolvedRef {
        name: "feature/scope".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];
    let checks = vec![
        CheckResult {
            name: "Cargo test".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: None,
        },
        CheckResult {
            name: "Clippy".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: None,
        },
    ];
    let scope = ScopeDecisions {
        cargo: ScopeDecision::Full {
            reason: "manifest or lockfile changed: Cargo.lock".to_string(),
            inputs: Some(3),
        },
        vitest: ScopeDecision::Full {
            reason: "no JavaScript or TypeScript source detected".to_string(),
            inputs: Some(3),
        },
        non_participating: vec![crate::checks::scope::NonParticipatingPath {
            path: "CHANGELOG.md".to_string(),
            rule: "root-changelog".to_string(),
        }],
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_run_json(RunJsonInput {
        dir: tmp.path(),
        artifacts_root: tmp.path(),
        config: &config,
        checks: &checks,
        skipped_checks: &[],
        heuristics: None,
        resolved_target: &resolved_target,
        resolved_bases: &resolved_bases,
        run_started_at: "2026-09-15T12:00:00Z",
        total_duration_secs: 1.5,
        stage_timings: &[],
        context_artifacts: &[],
        context_command_timings: &[],
        ledger: &crate::ledger::TaskLedger::new(),
        scope: Some(&scope),
        review_range: None,
        regression: None,
        coverage_history: None,
    })
    .expect("run json");

    let run: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(tmp.path().join("RUN.json")).unwrap())
            .expect("parse run json");
    let rows = run["checks"].as_array().expect("check rows");
    let cargo_test = rows
        .iter()
        .find(|row| row["name"] == "Cargo test")
        .expect("cargo test row");
    assert_eq!(cargo_test["scope"]["mode"].as_str(), Some("full"));
    assert_eq!(
        cargo_test["scope"]["reason"].as_str(),
        Some("manifest or lockfile changed: Cargo.lock")
    );
    assert_eq!(
        cargo_test["scope"]["non_participating"][0]["path"],
        "CHANGELOG.md"
    );
    assert_eq!(
        cargo_test["scope"]["non_participating"][0]["rule"],
        "root-changelog"
    );
    let clippy = rows
        .iter()
        .find(|row| row["name"] == "Clippy")
        .expect("clippy row");
    assert!(
        clippy.get("scope").is_none(),
        "a check with no test suite to scope must not claim a scope"
    );
}

#[test]
fn run_json_records_actual_output_dir_used_for_run() {
    let config = create_test_config(PolicyConfig::default());

    let resolved_target = ResolvedRef {
        name: "feature/runtime-target".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];

    let summary_dir = tempfile::tempdir().expect("summary tempdir");
    let actual_out_dir = summary_dir.path().join("actual-run-dir");

    generate_run_json_test!(
        summary_dir.path(),
        &actual_out_dir,
        &config,
        &[],
        None,
        &resolved_target,
        &resolved_bases,
        ("2026-03-08T12:00:00Z", 1.5),
        &[],
        &[],
        &[],
        None,
    )
    .expect("run json");

    let raw = std::fs::read_to_string(summary_dir.path().join("RUN.json")).expect("read run json");
    let run: serde_json::Value = serde_json::from_str(&raw).expect("parse run json");

    assert_eq!(
        run["artifacts_root"].as_str(),
        Some(actual_out_dir.to_string_lossy().as_ref())
    );
}

#[test]
fn run_json_uses_unused_symbols_key_for_heuristics_summary() {
    use crate::heuristics::{
        DeadParrot, HeuristicsResult, HeuristicsSummary, LoctreeAnalysis, TwinsAnalysis,
    };

    let config = create_test_config(PolicyConfig::default());
    let resolved_target = ResolvedRef {
        name: "feature/runtime-target".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];
    let heuristics = HeuristicsResult {
        loctree: Some(LoctreeAnalysis {
            available: true,
            twins: TwinsAnalysis {
                dead_parrots: vec![DeadParrot {
                    file: "src/lib.rs".to_string(),
                    symbol: "unused_helper".to_string(),
                    kind: "function".to_string(),
                    line: 42,
                }],
                exact_twins: vec![],
                total_symbols: 1,
            },
            ..Default::default()
        }),
        summary: HeuristicsSummary {
            dead_exports: 2,
            circular_imports: 1,
            dead_parrots: 1,
            exact_twins: 0,
            total_files: 10,
            total_loc: 100,
        },
        ..Default::default()
    };

    let summary_dir = tempfile::tempdir().expect("summary tempdir");
    generate_run_json_test!(
        summary_dir.path(),
        summary_dir.path(),
        &config,
        &[],
        Some(&heuristics),
        &resolved_target,
        &resolved_bases,
        ("2026-03-08T12:00:00Z", 1.5),
        &[],
        &[],
        &[],
        None,
    )
    .expect("run json");

    let raw = std::fs::read_to_string(summary_dir.path().join("RUN.json")).expect("read run json");
    let run: serde_json::Value = serde_json::from_str(&raw).expect("parse run json");
    let heuristics_json = &run["heuristics"];

    assert_eq!(heuristics_json["unused_symbols"].as_u64(), Some(1));
    assert!(heuristics_json.get("dead_parrots").is_none());
}

#[test]
fn run_json_marks_fast_remote_only_standard_flags_and_disabled_analysis() {
    let mut config = create_test_config(PolicyConfig::default());
    config.remote_only = true;
    config.run_tests = false;
    config.run_heuristics = false;

    let resolved_target = ResolvedRef {
        name: "feature/runtime-target".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: true,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];

    let summary_dir = tempfile::tempdir().expect("summary tempdir");
    generate_run_json_test!(
        summary_dir.path(),
        summary_dir.path(),
        &config,
        &[],
        None,
        &resolved_target,
        &resolved_bases,
        ("2026-03-08T12:00:00Z", 1.5),
        &[],
        &[],
        &[],
        None,
    )
    .expect("run json");

    let raw = std::fs::read_to_string(summary_dir.path().join("RUN.json")).expect("read run json");
    let run: serde_json::Value = serde_json::from_str(&raw).expect("parse run json");

    assert_eq!(run["flags"]["remote_only"].as_bool(), Some(true));
    assert_eq!(
        run["flags"]["fast_remote_only_standard"].as_bool(),
        Some(true)
    );
    assert_eq!(run["analysis"]["mode"].as_str(), Some("disabled"));
}

#[test]
fn run_json_records_stage_timings() {
    let config = create_test_config(PolicyConfig::default());

    let resolved_target = ResolvedRef {
        name: "feature/runtime-target".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];

    let summary_dir = tempfile::tempdir().expect("summary tempdir");
    let stage_timings = vec![
        StageTiming {
            label: "00_summary".to_string(),
            duration_secs: 0.25,
        },
        StageTiming {
            label: "report.json + dashboard".to_string(),
            duration_secs: 1.75,
        },
    ];

    generate_run_json_test!(
        summary_dir.path(),
        summary_dir.path(),
        &config,
        &[],
        None,
        &resolved_target,
        &resolved_bases,
        ("2026-03-08T12:00:00Z", 1.5),
        &stage_timings,
        &[],
        &[],
        None,
    )
    .expect("run json");

    let raw = std::fs::read_to_string(summary_dir.path().join("RUN.json")).expect("read run json");
    let run: serde_json::Value = serde_json::from_str(&raw).expect("parse run json");

    let timings = run["timings"].as_array().expect("timings array");
    assert_eq!(timings.len(), 2);
    assert_eq!(timings[0]["label"].as_str(), Some("00_summary"));
    assert_eq!(timings[0]["duration_secs"].as_f64(), Some(0.25));
    assert_eq!(
        timings[1]["label"].as_str(),
        Some("report.json + dashboard")
    );
    assert_eq!(timings[1]["duration_secs"].as_f64(), Some(1.75));
    assert_eq!(run["resources"]["requested_budget"], "safe");
    assert_eq!(run["resources"]["effective_budget"], "safe");
    assert_eq!(run["resources"]["parent_permits"], 1);
    assert_eq!(
        run["resources"]["child_worker_limit"],
        config.resource_plan.worker_limit
    );
    assert!(
        run["resources"]["schedule"]
            .as_str()
            .is_some_and(|schedule| schedule.starts_with("cheap orientation/checks"))
    );
}

#[test]
fn run_json_records_deferred_context_artifacts() {
    let mut config = create_test_config(PolicyConfig::default());
    config.remote_only = true;
    config.profile.has_tsconfig = true;

    let resolved_target = ResolvedRef {
        name: "feature/runtime-target".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: true,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];

    let summary_dir = tempfile::tempdir().expect("summary tempdir");
    let context_artifacts = vec![ContextArtifactDecision {
            key: "tsc_trace",
            path: "30_context/tsc-trace.log",
            generated: false,
            recommended: true,
            reason: "skipped by default in fast remote-only runs; generate when investigating because TypeScript check failed with module-resolution-style errors".to_string(),
        }];

    generate_run_json_test!(
        summary_dir.path(),
        summary_dir.path(),
        &config,
        &[],
        None,
        &resolved_target,
        &resolved_bases,
        ("2026-03-08T12:00:00Z", 1.5),
        &[],
        &context_artifacts,
        &[],
        None,
    )
    .expect("run json");

    let raw = std::fs::read_to_string(summary_dir.path().join("RUN.json")).expect("read run json");
    let run: serde_json::Value = serde_json::from_str(&raw).expect("parse run json");

    let context_artifacts = run["context_artifacts"]
        .as_array()
        .expect("context artifacts array");
    assert_eq!(context_artifacts.len(), 1);
    assert_eq!(context_artifacts[0]["key"].as_str(), Some("tsc_trace"));
    assert_eq!(context_artifacts[0]["generated"].as_bool(), Some(false));
    assert_eq!(context_artifacts[0]["recommended"].as_bool(), Some(true));
    assert!(
        context_artifacts[0]["reason"]
            .as_str()
            .expect("reason")
            .contains("TypeScript check failed")
    );
}

#[test]
fn run_json_records_context_command_timings() {
    let config = create_test_config(PolicyConfig::default());

    let resolved_target = ResolvedRef {
        name: "feature/runtime-target".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];

    let summary_dir = tempfile::tempdir().expect("summary tempdir");
    let context_commands = vec![
        ContextCommandTiming {
            label: "cargo tree".to_string(),
            artifact: Some("30_context/cargo-tree.txt".to_string()),
            status: "completed",
            started: true,
            duration_secs: 3.5,
            reason: None,
        },
        ContextCommandTiming {
            label: "tauri info".to_string(),
            artifact: Some("30_context/tauri-info.log".to_string()),
            status: "timed_out",
            started: true,
            duration_secs: 30.0,
            reason: Some("exceeded 30s context timeout".to_string()),
        },
    ];

    generate_run_json_test!(
        summary_dir.path(),
        summary_dir.path(),
        &config,
        &[],
        None,
        &resolved_target,
        &resolved_bases,
        ("2026-03-08T12:00:00Z", 1.5),
        &[],
        &[],
        &context_commands,
        None,
    )
    .expect("run json");

    let raw = std::fs::read_to_string(summary_dir.path().join("RUN.json")).expect("read run json");
    let run: serde_json::Value = serde_json::from_str(&raw).expect("parse run json");

    let context_commands = run["context_commands"]
        .as_array()
        .expect("context commands array");
    assert_eq!(context_commands.len(), 2);
    assert_eq!(context_commands[0]["label"].as_str(), Some("cargo tree"));
    assert_eq!(
        context_commands[0]["artifact"].as_str(),
        Some("30_context/cargo-tree.txt")
    );
    assert_eq!(context_commands[1]["status"].as_str(), Some("timed_out"));
    assert_eq!(context_commands[1]["duration_secs"].as_f64(), Some(30.0));
}

/// The `ledger` view is the run's account of the work it considered: every
/// lifecycle serializes with the evidence it holds and nothing else, under a
/// schema counter of its own.
#[test]
fn run_json_records_the_task_ledger() {
    use crate::checks::TreeState;
    use crate::ledger::{SubstrateKey, TaskEntry, TaskKey, TaskKind, TaskLedger, TaskState};

    let config = create_test_config(PolicyConfig::default());
    let resolved_target = ResolvedRef {
        name: "feature/ledger".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];

    let substrate = SubstrateKey {
        target_sha: Some("abc1234".to_string()),
        tree_state: Some(TreeState::Snapshot),
    };
    let ledger = TaskLedger::new();
    let record = |tool: &str, kind, state| {
        ledger.record(TaskEntry {
            key: TaskKey::new(tool, substrate.clone()),
            kind,
            state,
            queued_at: None,
            started_at: None,
        });
    };
    record(
        "TypeScript",
        TaskKind::Check,
        TaskState::Run {
            duration: Duration::from_millis(8130),
        },
    );
    record(
        "TypeScript",
        TaskKind::ContextArtifact,
        TaskState::Cached {
            cache_age_secs: Some(42),
            origin: SubstrateKey {
                target_sha: Some("older".to_string()),
                tree_state: Some(TreeState::LocalDirty),
            },
        },
    );
    record(
        "ESLint",
        TaskKind::ContextArtifact,
        TaskState::Reused {
            origin: substrate.clone(),
        },
    );
    record(
        "ESLint",
        TaskKind::Check,
        TaskState::Skipped {
            reason: "fast remote-only preset".to_string(),
        },
    );
    record(
        "cargo tree",
        TaskKind::ContextArtifact,
        TaskState::NotApplicable {
            reason: "no cargo project".to_string(),
        },
    );

    let summary_dir = tempfile::tempdir().expect("summary tempdir");
    generate_run_json_test!(
        summary_dir.path(),
        summary_dir.path(),
        &config,
        &[],
        None,
        &resolved_target,
        &resolved_bases,
        ("2026-03-08T12:00:00Z", 1.5),
        &[],
        &[],
        &[],
        None,
        &ledger,
    )
    .expect("run json");

    let raw = std::fs::read_to_string(summary_dir.path().join("RUN.json")).expect("read run json");
    let run: serde_json::Value = serde_json::from_str(&raw).expect("parse run json");

    assert_eq!(
        run["schema_version"].as_str(),
        Some("1.0"),
        "an additive view must not move the pack's schema version",
    );
    assert_eq!(run["ledger"]["schema"].as_u64(), Some(2));

    let entries = run["ledger"]["entries"].as_array().expect("ledger entries");
    assert_eq!(entries.len(), 5);

    assert_eq!(entries[0]["tool"].as_str(), Some("tsc"));
    assert_eq!(entries[0]["kind"].as_str(), Some("check"));
    assert_eq!(entries[0]["lifecycle"].as_str(), Some("run"));
    let duration = entries[0]["duration_secs"].as_f64().expect("duration");
    assert!(
        (duration - 8.13).abs() < 1e-4,
        "durations serialize as f32 seconds like the rest of RUN.json, got {duration}",
    );
    assert_eq!(
        entries[0]["substrate"],
        serde_json::json!({"target_sha": "abc1234", "tree_state": "snapshot"}),
        "the substrate speaks the same tree_state vocabulary as checks[]",
    );
    assert!(entries[0].get("reason").is_none());
    assert!(entries[0].get("cache_age_secs").is_none());

    assert_eq!(entries[1]["kind"].as_str(), Some("context_artifact"));
    assert_eq!(entries[1]["lifecycle"].as_str(), Some("cached"));
    assert_eq!(entries[1]["cache_age_secs"].as_u64(), Some(42));
    assert_eq!(
        entries[1]["origin"],
        serde_json::json!({"target_sha": "older", "tree_state": "local-dirty"}),
        "a replay reports the tree the ORIGINAL execution read",
    );

    assert_eq!(entries[2]["tool"].as_str(), Some("eslint"));
    assert_eq!(entries[2]["kind"].as_str(), Some("context_artifact"));
    assert_eq!(entries[2]["lifecycle"].as_str(), Some("reused"));
    assert_eq!(
        entries[2]["origin"],
        serde_json::json!({"target_sha": "abc1234", "tree_state": "snapshot"}),
        "reuse names the live gate's substrate, not a stored cache entry",
    );
    assert!(entries[2].get("cache_age_secs").is_none());
    assert!(entries[2].get("reason").is_none());

    assert_eq!(entries[3]["tool"].as_str(), Some("eslint"));
    assert_eq!(entries[3]["lifecycle"].as_str(), Some("skipped"));
    assert_eq!(
        entries[3]["reason"].as_str(),
        Some("fast remote-only preset")
    );

    assert_eq!(
        entries[4]["tool"].as_str(),
        Some("cargo_tree"),
        "a command with no gate counterpart is slugged from its own label",
    );
    assert_eq!(entries[4]["lifecycle"].as_str(), Some("not_applicable"));
}

/// The ledger already records queued_at vs started_at; the wire view must
/// keep that gap so a slow tool is distinguishable from a long resource wait.
#[test]
fn run_json_emits_queue_wait_when_admission_lagged() {
    use crate::checks::TreeState;
    use crate::ledger::{SubstrateKey, TaskEntry, TaskKey, TaskKind, TaskLedger, TaskState};

    let config = create_test_config(PolicyConfig::default());
    let resolved_target = ResolvedRef {
        name: "feature/queue-wait".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];
    let substrate = SubstrateKey {
        target_sha: Some("abc1234".to_string()),
        tree_state: Some(TreeState::Snapshot),
    };
    let started = std::time::Instant::now();
    let queued = started
        .checked_sub(Duration::from_secs(12))
        .expect("monotonic clock can subtract 12s");
    let ledger = TaskLedger::new();
    ledger.record(TaskEntry {
        key: TaskKey::new("Clippy", substrate),
        kind: TaskKind::Check,
        state: TaskState::Run {
            duration: Duration::from_secs(3),
        },
        queued_at: Some(queued),
        started_at: Some(started),
    });

    let summary_dir = tempfile::tempdir().expect("summary tempdir");
    generate_run_json_test!(
        summary_dir.path(),
        summary_dir.path(),
        &config,
        &[],
        None,
        &resolved_target,
        &resolved_bases,
        ("2026-03-08T12:00:00Z", 1.5),
        &[],
        &[],
        &[],
        None,
        &ledger,
    )
    .expect("run json");

    let raw = std::fs::read_to_string(summary_dir.path().join("RUN.json")).expect("read run json");
    let run: serde_json::Value = serde_json::from_str(&raw).expect("parse run json");
    let entries = run["ledger"]["entries"].as_array().expect("ledger entries");
    assert_eq!(entries.len(), 1);
    let wait = entries[0]["queue_wait_secs"]
        .as_f64()
        .expect("queue wait is serialized");
    assert!(
        (wait - 12.0).abs() < 0.05,
        "queue wait is started_at − queued_at in seconds, got {wait}"
    );
    assert!(
        entries[0].get("queued_at").is_none() && entries[0].get("started_at").is_none(),
        "absolute Instants are not part of the wire contract"
    );
}

/// A skip is decided before the run can know which tree it will read. By the
/// time `RUN.json` is written the run does know, and the entry must say so —
/// a reader of the pack cannot apply the in-memory fallback a later stage can.
#[test]
fn run_json_reports_the_reviewed_substrate_for_a_skip_recorded_before_it() {
    use crate::checks::TreeState;
    use crate::ledger::{SubstrateKey, TaskEntry, TaskKey, TaskKind, TaskLedger, TaskState};

    let config = create_test_config(PolicyConfig::default());
    let resolved_target = ResolvedRef {
        name: "feature/ledger".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let summary_dir = tempfile::tempdir().expect("summary tempdir");

    let ledger = TaskLedger::new();
    // The checks stage's first pass: no substrate resolved yet.
    ledger.record(TaskEntry {
        key: TaskKey::new("ESLint", SubstrateKey::default()),
        kind: TaskKind::Check,
        state: TaskState::Skipped {
            reason: "fast remote-only preset".to_string(),
        },
        queued_at: None,
        started_at: None,
    });
    // …and then the run materialises its shared snapshot.
    ledger.set_substrate(SubstrateKey {
        target_sha: Some("abc1234".to_string()),
        tree_state: Some(TreeState::Snapshot),
    });

    generate_run_json_test!(
        summary_dir.path(),
        summary_dir.path(),
        &config,
        &[],
        None,
        &resolved_target,
        &[],
        ("2026-03-08T12:00:00Z", 1.5),
        &[],
        &[],
        &[],
        None,
        &ledger,
    )
    .expect("run json");

    let raw = std::fs::read_to_string(summary_dir.path().join("RUN.json")).expect("read run json");
    let run: serde_json::Value = serde_json::from_str(&raw).expect("parse run json");
    assert_eq!(
        run["ledger"]["entries"][0]["substrate"],
        serde_json::json!({"target_sha": "abc1234", "tree_state": "snapshot"}),
        "the pack must name the tree the skip was a decision about",
    );
}

/// A run with no ledger entries still publishes the view, so a consumer can tell
/// "this pack records nothing" from "this pack is too old to have the section".
#[test]
fn run_json_ledger_view_is_always_present() {
    let config = create_test_config(PolicyConfig::default());
    let resolved_target = ResolvedRef {
        name: "feature/ledger".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let summary_dir = tempfile::tempdir().expect("summary tempdir");

    generate_run_json_test!(
        summary_dir.path(),
        summary_dir.path(),
        &config,
        &[],
        None,
        &resolved_target,
        &[],
        ("2026-03-08T12:00:00Z", 1.5),
        &[],
        &[],
        &[],
        None,
    )
    .expect("run json");

    let raw = std::fs::read_to_string(summary_dir.path().join("RUN.json")).expect("read run json");
    let run: serde_json::Value = serde_json::from_str(&raw).expect("parse run json");
    assert_eq!(run["ledger"]["schema"].as_u64(), Some(2));
    assert_eq!(
        run["ledger"]["entries"].as_array().map(Vec::len),
        Some(0),
        "an empty ledger is an empty list, not a missing section",
    );
}

#[test]
fn checks_status_lists_disabled_rust_quality_checks_as_skipped() {
    let mut config = create_test_config(PolicyConfig::default());
    config.run_tests = false;
    config.run_lint = false;
    let tmp = tempfile::tempdir().expect("tempdir");

    let checks = [build_heuristics_check(None, &config)];
    let skipped = [
        crate::checks::SkippedCheck {
            id: "clippy".to_string(),
            name: "Clippy".to_string(),
            reason: "lint disabled".to_string(),
        },
        crate::checks::SkippedCheck {
            id: "cargo_test".to_string(),
            name: "Cargo Test".to_string(),
            reason: "tests disabled".to_string(),
        },
    ];

    generate_checks_status_json(tmp.path(), &config, &checks, &skipped).expect("checks status");

    let raw =
        std::fs::read_to_string(tmp.path().join("checks-status.json")).expect("read checks status");
    let status: serde_json::Value = serde_json::from_str(&raw).expect("parse checks status");

    assert_eq!(status["clippy"].as_str(), Some("skipped (lint disabled)"));
    assert_eq!(
        status["cargo_test"].as_str(),
        Some("skipped (tests disabled)")
    );
    // cargo geiger is opt-in via --security-full: cleanly absent from the
    // status surface, never a "skipped (security disabled)" caveat.
    assert!(status.get("cargo_geiger").is_none());
    assert_eq!(
        status["heuristics_loctree"].as_str(),
        Some("skipped (heuristics disabled)")
    );
}

#[test]
fn checks_status_includes_geiger_when_security_full() {
    let mut config = create_test_config(PolicyConfig::default());
    config.security_full = true;
    let tmp = tempfile::tempdir().expect("tempdir");

    let skipped = [crate::checks::SkippedCheck {
        id: "cargo_geiger".to_string(),
        name: "Cargo Geiger".to_string(),
        reason: "tool not installed".to_string(),
    }];
    generate_checks_status_json(tmp.path(), &config, &[], &skipped).expect("checks status");

    let raw =
        std::fs::read_to_string(tmp.path().join("checks-status.json")).expect("read checks status");
    let status: serde_json::Value = serde_json::from_str(&raw).expect("parse checks status");

    // With the full tier opted in, geiger rejoins the status surface.
    assert!(status.get("cargo_geiger").is_some());
}

#[test]
fn checks_status_explains_fast_remote_only_preset() {
    let mut config = create_test_config(PolicyConfig::default());
    config.remote_only = true;
    config.run_tests = false;
    config.run_heuristics = false;
    let tmp = tempfile::tempdir().expect("tempdir");

    let checks = [build_heuristics_check(None, &config)];
    let skipped = ["Cargo Test", "Clippy", "Rustfmt"].map(|name| crate::checks::SkippedCheck {
        id: check_id_from_name(name),
        name: name.to_string(),
        reason: "fast remote-only preset".to_string(),
    });

    generate_checks_status_json(tmp.path(), &config, &checks, &skipped).expect("checks status");

    let raw =
        std::fs::read_to_string(tmp.path().join("checks-status.json")).expect("read checks status");
    let status: serde_json::Value = serde_json::from_str(&raw).expect("parse checks status");

    assert_eq!(
        status["cargo_test"].as_str(),
        Some("skipped (fast remote-only preset)")
    );
    assert_eq!(
        status["clippy"].as_str(),
        Some("skipped (fast remote-only preset)")
    );
    assert_eq!(
        status["rustfmt"].as_str(),
        Some("skipped (fast remote-only preset)")
    );
    assert_eq!(
        status["heuristics_loctree"].as_str(),
        Some("skipped (fast remote-only preset)")
    );
}

#[test]
fn checks_status_includes_loctree_heuristics_when_available() {
    let mut config = create_test_config(PolicyConfig::default());
    config.run_heuristics = true;
    let mut heuristics = HeuristicsResult::default();
    heuristics.loctree = Some(crate::heuristics::LoctreeAnalysis {
        available: true,
        ..Default::default()
    });
    heuristics.summary.total_files = 10; // non-zero so it's not skipped
    let tmp = tempfile::tempdir().expect("tempdir");
    let checks = [build_heuristics_check(Some(&heuristics), &config)];

    generate_checks_status_json(tmp.path(), &config, &checks, &[]).expect("checks status");

    let raw =
        std::fs::read_to_string(tmp.path().join("checks-status.json")).expect("read checks status");
    let status: serde_json::Value = serde_json::from_str(&raw).expect("parse checks status");
    assert_eq!(status["heuristics_loctree"].as_str(), Some("passed"));
}

#[test]
fn synthetic_heuristics_check_records_the_tree_it_scanned() {
    // heuristics_loctree gates the pack like any other check, so PROVENANCE.json
    // must be able to name the tree behind it. In snapshot mode that is the
    // extracted target tree — `git archive` writes the commit and nothing else,
    // so the scan really is exactly that commit.
    use crate::checks::TreeState;
    use crate::heuristics::{HeuristicsResult, HeuristicsSummary, LoctreeAnalysis};

    let heuristics = HeuristicsResult {
        loctree: Some(LoctreeAnalysis {
            available: true,
            ..Default::default()
        }),
        summary: HeuristicsSummary {
            total_files: 12,
            ..Default::default()
        },
        analysis_root: Some("/tmp/prview/repo/abc1234-1".to_string()),
        analysis_sha: Some("abc1234abc1234abc1234abc1234abc1234abc12".to_string()),
        started_at: Some("2026-08-22T10:00:00+02:00".to_string()),
        finished_at: Some("2026-08-22T10:00:04+02:00".to_string()),
        ..Default::default()
    };

    let config = create_test_config(PolicyConfig::default());
    let prov = build_heuristics_check(Some(&heuristics), &config)
        .provenance
        .expect("a gating signal must name its substrate");

    assert_eq!(prov.cwd, "/tmp/prview/repo/abc1234-1");
    assert_eq!(
        prov.target_sha.as_deref(),
        Some("abc1234abc1234abc1234abc1234abc1234abc12"),
    );
    assert_eq!(prov.tree_state, Some(TreeState::Snapshot));
    assert_eq!(prov.started_at, "2026-08-22T10:00:00+02:00");
}

#[test]
fn synthetic_heuristics_check_leaves_an_unnamed_snapshot_unknown() {
    // A pack written before the analysis commit was recorded still has its
    // analysis root. Report the directory, and stop there: guessing that it
    // holds the target commit is exactly the false certification the manifest
    // exists to prevent.
    use crate::heuristics::{HeuristicsResult, HeuristicsSummary, LoctreeAnalysis};

    let heuristics = HeuristicsResult {
        loctree: Some(LoctreeAnalysis {
            available: true,
            ..Default::default()
        }),
        summary: HeuristicsSummary {
            total_files: 12,
            ..Default::default()
        },
        analysis_root: Some("/tmp/prview/repo/older-pack".to_string()),
        ..Default::default()
    };

    let config = create_test_config(PolicyConfig::default());
    let prov = build_heuristics_check(Some(&heuristics), &config)
        .provenance
        .expect("the scanned directory is known even when its commit is not");

    assert_eq!(prov.cwd, "/tmp/prview/repo/older-pack");
    assert_eq!(prov.target_sha, None);
    assert_eq!(prov.tree_state, None);
}

#[test]
fn synthetic_heuristics_check_skips_zero_file_scan() {
    use crate::heuristics::{HeuristicsResult, HeuristicsSummary, LoctreeAnalysis};

    let heuristics = HeuristicsResult {
        loctree: Some(LoctreeAnalysis {
            available: true,
            ..Default::default()
        }),
        summary: HeuristicsSummary {
            total_files: 0,
            ..Default::default()
        },
        ..Default::default()
    };

    let config = create_test_config(PolicyConfig::default());
    let check = build_heuristics_check(Some(&heuristics), &config);

    assert_eq!(check.name, "heuristics_loctree");
    assert_eq!(check.status, CheckStatus::Skipped);
    assert!(check.output.contains("total_files=0"));
}

#[test]
fn merge_gate_marks_heuristics_disabled_as_not_run() {
    let config = create_test_config(PolicyConfig::default());
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "feature/runtime-target".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &[],
        Some(&HeuristicsResult::default()),
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");
    let heuristics_check = gate["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|c| c["id"] == "heuristics_loctree"))
        .expect("heuristics_loctree check");

    assert_eq!(heuristics_check["status"].as_str(), Some("skipped"));
    assert_eq!(heuristics_check["class"].as_str(), Some("SKIP"));
    assert_eq!(heuristics_check["blocking"].as_bool(), Some(false));
    for field in [
        "execution_state",
        "outcome",
        "policy_conclusion",
        "confidence_impact",
        "merge_impact",
        "reason",
    ] {
        assert!(
            heuristics_check.get(field).is_some(),
            "fallback heuristics row must preserve {field}"
        );
    }
}

#[test]
fn merge_gate_files_field_omits_inline_findings_path_when_no_findings() {
    let config = create_test_config(PolicyConfig::default());
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &[],
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");

    assert_eq!(
        gate["files"]["merge_gate_json"].as_str(),
        Some("00_summary/MERGE_GATE.json")
    );
    assert!(gate["inline_findings"]["file"].is_null());
    assert!(gate["files"]["inline_findings"].is_null());
    assert_eq!(
        gate["files"]["full_patch"].as_str(),
        Some("10_diff/full.patch")
    );
    assert_eq!(
        gate["files"]["checks_log"].as_str(),
        Some("20_quality/full-checks.log")
    );
}

#[test]
fn merge_gate_includes_inline_findings_path_when_sarif_exists() {
    let config = create_test_config(PolicyConfig::default());
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "warnings".to_string(),
        findings_count: 1,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &[],
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");

    assert_eq!(
        gate["inline_findings"]["file"].as_str(),
        Some("30_context/INLINE_FINDINGS.sarif")
    );
    assert_eq!(
        gate["files"]["inline_findings"].as_str(),
        Some("30_context/INLINE_FINDINGS.sarif")
    );
}

#[test]
fn merge_gate_surfaces_review_caveats_when_merge_needs_review() {
    let config = create_test_config(PolicyConfig::default());
    let checks = vec![
        CheckResult {
            name: "Cargo test".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: "ok".to_string(),
            cached: false,
            provenance: None,
        },
        CheckResult {
            name: "Clippy".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: "ok".to_string(),
            cached: false,
            provenance: None,
        },
    ];
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "warnings".to_string(),
        findings_count: 1,
        dashboard_findings: vec![DashboardFinding {
            file: None,
            line: None,
            level: "warning",
            check_name: "heuristics_loctree".to_string(),
            check_id: "heuristics_loctree".to_string(),
            message: "dead exports=1".to_string(),
            in_diff: Some(true),
        }],
    };
    let breaking = vec![BreakingFinding {
        file: "src/lib.rs".to_string(),
        kind: BreakingKind::RemovedSymbol {
            symbol_type: "function".to_string(),
        },
        line: "pub fn old_api()".to_string(),
        risk_level: BreakingRisk::High,
    }];
    let coverage = CoverageDelta {
        total_source: 4,
        covered_count: 1,
        pct: Some(25),
        uncovered: vec![crate::artifacts::signal::CoverageFile {
            status: 'M',
            path: "src/lib.rs".to_string(),
        }],
        covered: vec![],
        non_code_count: 0,
        ghost_tests: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &checks,
        None,
        &inline,
        &breaking,
        &coverage,
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");
    assert_eq!(
        gate["decision"]["recommended_label"].as_str(),
        Some("MERGE WITH REVIEW")
    );
    // Three descriptive caveats (breaking breakdown, coverage, inline finding)
    // plus the breaking-change escalation reason caveat (critic-1).
    assert_eq!(
        gate["decision"]["review_caveats"]
            .as_array()
            .map(|items| items.len()),
        Some(4)
    );
    assert!(
        gate["decision"]["review_caveats"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item
                .as_str()
                .is_some_and(|text| text == "breaking API change detected: 1 finding"))),
        "breaking change must escalate with an explicit reason caveat"
    );
}

#[test]
fn build_review_caveats_include_orphaned_test_candidates() {
    let coverage = CoverageDelta {
        total_source: 2,
        covered_count: 2,
        pct: Some(100),
        uncovered: vec![],
        covered: vec![],
        non_code_count: 0,
        ghost_tests: vec![crate::artifacts::signal::CoveragePair {
            src_status: 'D',
            src_path: "src/foo.rs".to_string(),
            test_status: 'M',
            test_path: "tests/foo_test.rs".to_string(),
            tier: crate::artifacts::signal::CoverageMatchTier::High,
        }],
    };

    let caveats = build_review_caveats(&[], &coverage, 0);

    assert!(
        caveats
            .iter()
            .any(|caveat| caveat == "1 orphaned test candidate")
    );
}

#[test]
fn merge_gate_splits_introduced_and_preexisting_inline_findings() {
    let config = create_test_config(PolicyConfig::default());
    let mk = |in_diff: bool| DashboardFinding {
        file: None,
        line: None,
        level: "warning",
        check_name: "Semgrep scan".to_string(),
        check_id: "semgrep_scan".to_string(),
        message: "finding".to_string(),
        in_diff: Some(in_diff),
    };
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "warnings".to_string(),
        findings_count: 5,
        dashboard_findings: vec![mk(true), mk(false), mk(false), mk(false), mk(false)],
    };
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &[],
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");
    let inline_obj = &gate["inline_findings"];
    assert_eq!(inline_obj["findings_count"].as_u64(), Some(5));
    assert_eq!(
        inline_obj["introduced_count"].as_u64(),
        Some(1),
        "one finding is in the diff"
    );
    assert_eq!(
        inline_obj["preexisting_count"].as_u64(),
        Some(4),
        "four findings are pre-existing whole-repo debt"
    );
}

#[test]
fn merge_gate_splits_preexisting_quality_failures_from_inline_findings() {
    let config = create_test_config(PolicyConfig::default());
    let cargo_root = tempfile::tempdir().expect("cargo root");
    let checks = vec![
        CheckResult {
            name: "Cargo audit".to_string(),
            status: CheckStatus::Failed,
            duration: Duration::from_secs(1),
            output: sample_cargo_audit_output(),
            cached: false,
            provenance: Some(CheckProvenance {
                command: "cargo audit --json".to_string(),
                tool_version: None,
                cwd: cargo_root.path().display().to_string(),
                exit_code: Some(1),
                started_at: "2026-01-01T00:00:00Z".to_string(),
                finished_at: "2026-01-01T00:00:01Z".to_string(),
                hard_fail_signatures: vec![],
                cache_key: None,
                target_sha: None,
                tree_state: None,
                executed_scope: None,
            }),
        },
        // Satisfy required Rust quality signals so they don't add unclassified gaps
        CheckResult {
            name: "Cargo test".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: "test result: ok".to_string(),
            cached: false,
            provenance: None,
        },
        CheckResult {
            name: "Clippy".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: "ok".to_string(),
            cached: false,
            provenance: None,
        },
    ];
    let inline = generate_inline_findings(cargo_root.path(), &checks, &[], None, None)
        .expect("inline findings");
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];

    generate_merge_gate_test!(
        cargo_root.path(),
        &config,
        &checks,
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw =
        std::fs::read_to_string(cargo_root.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");

    // Pre-existing failures still appear in quality_failures (backward compat)
    assert!(
        gate["decision"]["quality_failures"]
            .as_array()
            .is_some_and(|failures| failures.iter().any(|value| value == "Cargo audit"))
    );
    // ...and are also classified separately
    assert!(
        gate["decision"]["preexisting_quality_failures"]
            .as_array()
            .is_some_and(|failures| failures.iter().any(|value| value == "Cargo audit"))
    );
    assert!(
        gate["decision"]["quality_failure_details"]
            .as_array()
            .is_some_and(|details| details.iter().any(|detail| {
                detail["name"] == "Cargo audit"
                    && detail["classification"].as_str() == Some("pre-existing")
            }))
    );
    // Pre-existing failures do NOT block: quality_pass should be true
    assert_eq!(gate["decision"]["quality_pass"].as_bool(), Some(true));
    // Pre-existing failures surface as review caveats
    assert!(
        gate["decision"]["review_caveats"]
            .as_array()
            .is_some_and(|caveats| caveats.iter().any(|c| c
                .as_str()
                .is_some_and(|s| s.contains("Pre-existing") && s.contains("Cargo audit"))))
    );
}

#[test]
fn merge_gate_reason_mentions_preexisting_failures_under_merge_with_review() {
    let config = test_config_builder()
        .target(Some("feature/ui-lint"))
        .bases(&["main"])
        .profile(test_js_profile(true))
        .execution_mode(ExecutionMode::Standard)
        .run_tests(false)
        .run_lint(true)
        .do_fetch(false)
        .use_cache(false)
        .create_zip(false)
        .policy(PolicyConfig::default())
        .build();
    let checks = vec![CheckResult {
        name: "ESLint".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(1),
        output: "src/e2e/legacy.spec.ts:10:5: error Unexpected any".to_string(),
        cached: false,
        provenance: None,
    }];
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "warnings".to_string(),
        findings_count: 1,
        dashboard_findings: vec![DashboardFinding {
            file: None,
            line: None,
            level: "error",
            check_name: "ESLint".to_string(),
            check_id: "eslint".to_string(),
            message: "Unexpected any".to_string(),
            in_diff: Some(false),
        }],
    };
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];
    let tmp = tempfile::tempdir().expect("tempdir");

    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &checks,
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");

    // Pre-existing failures no longer block or degrade the verdict, but they do
    // require explicit review.
    assert_eq!(
        gate["decision"]["recommended_label"].as_str(),
        Some("MERGE WITH REVIEW")
    );
    assert_eq!(gate["decision"]["quality_pass"].as_bool(), Some(true));
    // Pre-existing failures surface as a review caveat alongside the inline finding
    assert!(
        gate["decision"]["review_caveats"]
            .as_array()
            .is_some_and(|caveats| caveats.iter().any(|c| c
                .as_str()
                .is_some_and(|s| s.contains("Pre-existing") && s.contains("ESLint"))))
    );
    assert!(
        gate["decision"]["decision_reason"]
            .as_str()
            .is_some_and(|reason| {
                reason.contains("1 pre-existing") && reason.contains("review signal")
            })
    );
}

#[test]
fn merge_gate_marks_skipped_rust_quality_signals_as_review_caveats() {
    let config = create_test_config(PolicyConfig::default());

    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![];
    let skipped = vec![
        crate::checks::SkippedCheck {
            id: "cargo_test".to_string(),
            name: "Cargo test".to_string(),
            reason: "disabled for this run".to_string(),
        },
        crate::checks::SkippedCheck {
            id: "clippy".to_string(),
            name: "Clippy".to_string(),
            reason: "disabled for this run".to_string(),
        },
    ];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &[],
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &skipped,
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");

    // PolicyEngine: skipped checks with Warn severity → Advisory → review caveats
    let caveats = gate["decision"]["review_caveats"]
        .as_array()
        .expect("review_caveats array");
    assert!(caveats.iter().any(|item| {
        item.as_str()
            .is_some_and(|s| s.contains("Cargo test") && s.contains("skipped"))
    }));
    assert!(caveats.iter().any(|item| {
        item.as_str()
            .is_some_and(|s| s.contains("Clippy") && s.contains("skipped"))
    }));
    // Analysis should be degraded due to skipped Warn-severity checks
    assert_eq!(
        gate["decision"]["analysis_status"].as_str(),
        Some("degraded")
    );
}

#[test]
fn merge_gate_surfaces_skipped_cargo_geiger_when_security_was_requested() {
    let mut config = create_test_config(PolicyConfig::default());
    config.run_security = true;

    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![];
    let skipped_checks = vec![crate::checks::SkippedCheck {
        id: "cargo_geiger".to_string(),
        name: "Cargo geiger".to_string(),
        reason: "cannot run in current context (profile=Rust)".to_string(),
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &[],
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &skipped_checks,
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");
    // PolicyEngine: skipped check with Warn severity → Advisory → review caveat
    assert!(
        gate["decision"]["review_caveats"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item
                .as_str()
                .is_some_and(|s| s.contains("Cargo geiger") && s.contains("skipped"))))
    );
}

#[test]
fn merge_gate_surfaces_runtime_skipped_cargo_geiger() {
    // A runtime Skipped (timeout or virtual manifest) lands in `checks`, not
    // `skipped_checks`; the gate must still surface the security advisory.
    for (output, label) in [
        (
            "cargo geiger skipped: cargo timed out after 600s",
            "timed out",
        ),
        (
            "error: the manifest is a virtual manifest, but this command requires running against an actual package",
            "virtual manifest",
        ),
    ] {
        let mut config = create_test_config(PolicyConfig::default());
        config.run_security = true;

        let inline = InlineFindingsSummary {
            cargo_audit: None,
            status: "passed".to_string(),
            findings_count: 0,
            dashboard_findings: vec![],
        };
        let resolved_target = ResolvedRef {
            name: "main".to_string(),
            commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
            is_remote: false,
        };
        let resolved_bases = vec![];
        let checks = vec![CheckResult {
            name: "Cargo geiger".to_string(),
            status: CheckStatus::Skipped,
            duration: std::time::Duration::ZERO,
            output: output.to_string(),
            cached: false,
            provenance: None,
        }];

        let tmp = tempfile::tempdir().expect("tempdir");
        generate_merge_gate_test!(
            tmp.path(),
            &config,
            &checks,
            None,
            &inline,
            &[],
            &CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            &[], // no pre-run skipped_checks — the skip happened at runtime
            &resolved_target,
            &resolved_bases,
        )
        .expect("merge gate");

        let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
        let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");
        let caveats: Vec<&str> = gate["decision"]["review_caveats"]
            .as_array()
            .expect("caveats array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        let matching = caveats
            .iter()
            .filter(|c| c.starts_with("cargo geiger skipped for this run"))
            .count();
        assert_eq!(
            matching, 1,
            "exactly one geiger skip caveat expected for {label}, got {caveats:?}"
        );
    }
}

#[test]
fn merge_gate_surfaces_cargo_audit_informational_warnings_as_review_caveat() {
    // The status here used to be `Passed`, which was a fiction: a cargo-audit run
    // carrying an unmaintained-crate advisory reports `Warnings`. The injected
    // `Passed` kept the check out of the quality summary entirely and therefore
    // masked the warning→failure bug this test now also guards.
    let config = create_test_config(PolicyConfig::default());
    let checks = vec![CheckResult {
            name: "Cargo audit".to_string(),
            status: CheckStatus::Warnings,
            duration: Duration::from_secs(1),
            output: r#"{"vulnerabilities":{"found":false,"count":0,"list":[]},"warnings":{"unmaintained":[{"kind":"unmaintained","package":{"name":"paste","version":"1.0.15"},"advisory":{"id":"RUSTSEC-2024-0436"}}]}}"#.to_string(),
            cached: false,
            provenance: None,
        }];
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![];
    let tmp = tempfile::tempdir().expect("tempdir");

    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &checks,
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");
    assert!(
        gate["decision"]["review_caveats"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item
                .as_str()
                .is_some_and(|text| text.contains("Cargo audit note: 1 informational advisory"))))
    );
    assert!(
        gate["decision"]["review_caveats"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item
                .as_str()
                .is_some_and(|text| text.contains("paste (unmaintained)"))))
    );

    // A warning-level check that produced no locatable finding classifies as
    // `Unclassified`, but it is a WARNING — it must not be counted as a failed
    // quality check. Before the origin split this exact shape flipped
    // `quality_pass` to false and printed "1 quality check failed".
    assert_eq!(
        gate["decision"]["quality_pass"].as_bool(),
        Some(true),
        "an unlocated warning is not a quality failure: {}",
        gate["decision"]
    );
    assert!(
        !raw.contains("quality check failed") && !raw.contains("quality checks failed"),
        "MERGE_GATE.json must not describe warnings as failed quality checks: {raw}"
    );
    // The verdict itself is unchanged: Warnings still reach the policy engine as
    // an advisory signal, so the run stays CONDITIONAL — only the label is honest.
    assert_eq!(
        gate["decision"]["verdict"].as_str(),
        Some("CONDITIONAL"),
        "warning-level advisory keeps the CONDITIONAL verdict"
    );
    // …and the analysis is no longer degraded by a phantom quality failure.
    assert_eq!(
        gate["decision"]["analysis_status"].as_str(),
        Some("complete"),
        "no failed check means the analysis is complete, not degraded"
    );
}

#[test]
fn merge_gate_names_the_origin_of_every_quality_failure_entry() {
    // The origin split lives in memory only until the pack states it. Read from
    // disk, `introduced_quality_failures: ["Rustfmt"]` next to `quality_pass:
    // true` is a pack contradicting itself: the array claims a failure, the flag
    // claims nothing failed, and nothing in the JSON explains which is right.
    let config = create_test_config(PolicyConfig::default());
    let checks = vec![
        CheckResult {
            name: "Rustfmt".to_string(),
            status: CheckStatus::Warnings,
            duration: Duration::from_secs(1),
            output: "Diff in src/new.rs at line 1".to_string(),
            cached: false,
            provenance: None,
        },
        CheckResult {
            name: "Clippy".to_string(),
            status: CheckStatus::Failed,
            duration: Duration::from_secs(1),
            output: "src/new.rs:1: error".to_string(),
            cached: false,
            provenance: None,
        },
    ];
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let tmp = tempfile::tempdir().expect("tempdir");

    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &checks,
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &[],
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");

    let details = gate["decision"]["quality_failure_details"]
        .as_array()
        .expect("details array");
    let origin_of = |name: &str| {
        details
            .iter()
            .find(|detail| detail["name"] == name)
            .unwrap_or_else(|| panic!("`{name}` missing from quality_failure_details: {details:?}"))
            ["origin"]
            .as_str()
            .map(str::to_string)
    };
    assert_eq!(
        origin_of("Rustfmt"),
        Some("warning".to_string()),
        "a warning-level entry must say so on the wire: {gate}"
    );
    assert_eq!(
        origin_of("Clippy"),
        Some("failure".to_string()),
        "a hard failure must stay distinguishable from a warning: {gate}"
    );

    // A new readable field is a MINOR schema change; a pack that carries it and
    // still claims 2.1 lies to `tools/validate_merge_gate.py` and to any reader
    // deciding whether `origin` can be trusted to be present.
    assert_eq!(
        gate["schema_version"].as_str(),
        Some(crate::gate::MERGE_GATE_SCHEMA_VERSION),
        "the pack stamps the schema this build writes"
    );
    assert_eq!(
        crate::gate::MERGE_GATE_SCHEMA_VERSION,
        "3.2",
        "nullable policy source changed the MAJOR while retaining typed enforcement proof; \
         3.2 adds evidence-scope metadata on top of the per-check `scope` object"
    );
}

#[test]
fn merge_gate_does_not_fail_fast_remote_only_for_expected_rust_gaps() {
    let mut config = create_test_config(PolicyConfig::default());
    config.run_tests = false;
    config.run_lint = true;
    config.remote_only = true;

    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &[],
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");
    assert_eq!(
        gate["decision"]["quality_failures"]
            .as_array()
            .map(|items| items.len()),
        Some(0)
    );
    assert!(
        !gate["decision"]["review_caveats"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|item| item.as_str() == Some("cargo test skipped for this run")))
    );
    assert!(
        !gate["decision"]["review_caveats"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|item| item.as_str() == Some("clippy skipped for this run")))
    );
}

#[test]
fn merge_gate_blocks_missing_rust_quality_signal_when_policy_sets_block() {
    let mut policy = PolicyConfig {
        mode: PolicyMode::Warn,
        ..PolicyConfig::default()
    };
    policy
        .checks
        .insert("cargo_test".to_string(), PolicySeverity::Block);

    let config = create_test_config(policy);

    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "main".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![];
    let skipped = vec![crate::checks::SkippedCheck {
        id: "cargo_test".to_string(),
        name: "Cargo test".to_string(),
        reason: "disabled for this run".to_string(),
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &[CheckResult {
            name: "Clippy".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_secs(1),
            output: "ok".to_string(),
            cached: false,
            provenance: None,
        }],
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &skipped,
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");

    // PolicyEngine: skipped check with Block severity → Blocked conclusion
    assert_eq!(gate["decision"]["allow_merge"].as_bool(), Some(false));
    assert_eq!(gate["decision"]["verdict"].as_str(), Some("BLOCK"));
    assert_eq!(
        gate["decision"]["analysis_status"].as_str(),
        Some("incomplete")
    );
}

#[test]
fn merge_gate_skipped_cargo_geiger_with_ignore_severity_produces_no_caveat() {
    // PolicyEngine: skipped check with Ignore severity → Satisfied → no caveat
    let mut policy = PolicyConfig::default();
    policy
        .checks
        .insert("cargo_geiger".to_string(), PolicySeverity::Ignore);
    let config = create_test_config(policy);
    let tmp = tempfile::tempdir().expect("tempdir");
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "feature/runtime-target".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: false,
    }];

    let skipped = vec![crate::checks::SkippedCheck {
        id: "cargo_geiger".to_string(),
        name: "Cargo geiger".to_string(),
        reason: "cannot run in current context".to_string(),
    }];

    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &[],
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &skipped,
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");
    let caveats = gate["decision"]["review_caveats"]
        .as_array()
        .expect("caveats array");
    assert!(
        !caveats.iter().any(|c| {
            let s = c.as_str().unwrap_or("");
            s.contains("Cargo geiger")
        }),
        "Ignore-severity skipped check should not produce caveat, got: {:?}",
        caveats
    );
}

#[test]
fn failures_summary_turns_cargo_audit_into_human_summary() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let summary_dir = tmp.path().join("00_summary");
    std::fs::create_dir_all(&summary_dir).expect("summary dir");
    std::fs::create_dir_all(tmp.path().join("30_context")).expect("context dir");
    std::fs::write(
        tmp.path().join("30_context/cargo-tree.txt"),
        sample_cargo_tree_output(),
    )
    .expect("cargo tree");
    let checks = vec![CheckResult {
        name: "Cargo audit".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(2),
        output: sample_cargo_audit_output(),
        cached: false,
        provenance: None,
    }];

    generate_failures_summary(&summary_dir, &checks).expect("failures summary");
    let content = std::fs::read_to_string(summary_dir.join("FAILURES_SUMMARY.md")).expect("read");

    assert!(content.contains("2 security advisories affecting 2 locked dependencies"));
    assert!(content.contains("### Advisories"));
    assert!(content.contains("`RUSTSEC-2024-0001` critical in `example-crate@0.3.1`"));
    assert!(content.contains("Fix: `>=0.3.2`"));
    assert!(!content.contains("\"vulnerabilities\""));
    assert!(!content.contains("\"count\": 2"));
}

#[test]
fn failures_summary_is_written_when_no_checks_failed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let summary_dir = tmp.path().join("00_summary");
    std::fs::create_dir_all(&summary_dir).expect("summary dir");
    let checks = vec![CheckResult {
        name: "Cargo test".to_string(),
        status: CheckStatus::Passed,
        duration: Duration::from_secs(2),
        output: String::new(),
        cached: false,
        provenance: None,
    }];

    generate_failures_summary(&summary_dir, &checks).expect("failures summary");
    let content = std::fs::read_to_string(summary_dir.join("FAILURES_SUMMARY.md")).expect("read");

    assert!(content.contains("# Failures Summary"));
    assert!(content.contains("No blocking check failures."));
    assert!(content.contains("1 check(s) recorded."));
}

#[test]
fn gate_result_json_carries_the_scanned_tree_provenance() {
    // The substrate a gate ran on must survive into the artifact: without
    // target_sha + tree_state a reader cannot tell whether the gate saw the
    // reviewed commit or an uncommitted local tree. Absent fields stay absent
    // (older packs and non-git substrates must not grow null keys).
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = CheckResult {
        name: "Ruff".to_string(),
        status: CheckStatus::Passed,
        duration: Duration::from_secs(1),
        output: String::new(),
        cached: false,
        provenance: Some(CheckProvenance {
            command: "ruff check .".to_string(),
            tool_version: None,
            cwd: "[external]/tmp/snapshot".to_string(),
            exit_code: Some(0),
            started_at: "2026-01-01T00:00:00Z".to_string(),
            finished_at: "2026-01-01T00:00:01Z".to_string(),
            hard_fail_signatures: vec![],
            cache_key: None,
            target_sha: Some("a".repeat(40)),
            tree_state: Some(crate::checks::TreeState::Snapshot),
            executed_scope: None,
        }),
    };

    generate_gate_results(tmp.path(), std::slice::from_ref(&base)).expect("gate results");
    let value: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("ruff.result.json")).expect("read json"),
    )
    .expect("parse json");
    assert_eq!(value["target_sha"].as_str(), Some("a".repeat(40).as_str()));
    assert_eq!(value["tree_state"].as_str(), Some("snapshot"));

    let mut unknown = base;
    if let Some(prov) = unknown.provenance.as_mut() {
        prov.target_sha = None;
        prov.tree_state = None;
    }
    generate_gate_results(tmp.path(), &[unknown]).expect("gate results");
    let value: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("ruff.result.json")).expect("read json"),
    )
    .expect("parse json");
    assert!(value.get("target_sha").is_none());
    assert!(value.get("tree_state").is_none());
}

#[test]
fn gate_result_json_has_failed_tests_for_cargo_test() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let checks = vec![CheckResult {
        name: "Cargo test".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(1),
        output: "\
thread 'tests::bad' panicked at src/lib.rs:42:5:
assertion failed
test tests::bad ... FAILED

failures:

---- tests::bad stdout ----

failures:
    tests::bad

test result: FAILED. 0 passed; 1 failed
"
        .to_string(),
        cached: false,
        provenance: Some(CheckProvenance {
            command: "cargo test --lib --tests --no-fail-fast".to_string(),
            tool_version: None,
            cwd: "/tmp/repo".to_string(),
            exit_code: Some(101),
            started_at: "2026-01-01T00:00:00Z".to_string(),
            finished_at: "2026-01-01T00:00:01Z".to_string(),
            hard_fail_signatures: vec!["SIGABRT".to_string()],
            cache_key: None,
            target_sha: None,
            tree_state: None,
            executed_scope: None,
        }),
    }];

    generate_gate_results(tmp.path(), &checks).expect("gate results");

    let raw =
        std::fs::read_to_string(tmp.path().join("cargo_test.result.json")).expect("read json");
    let value: serde_json::Value = serde_json::from_str(&raw).expect("parse json");

    assert_eq!(
        value["failed_tests"].as_array(),
        Some(&vec![serde_json::Value::String("tests::bad".to_string())])
    );
    assert_eq!(value["failed_test_count"].as_u64(), Some(1));
}

#[test]
fn failures_summary_lists_failed_cargo_tests_and_prefers_test_root_cause() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let summary_dir = tmp.path().join("00_summary");
    std::fs::create_dir_all(&summary_dir).expect("summary dir");

    let checks = vec![CheckResult {
        name: "Cargo test".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(1),
        output: "\
thread 'tests::bad' panicked at src/lib.rs:42:5:
assertion failed
test tests::bad ... FAILED

failures:

---- tests::bad stdout ----

failures:
    tests::bad

test result: FAILED. 0 passed; 1 failed
"
        .to_string(),
        cached: false,
        provenance: Some(CheckProvenance {
            command: "cargo test --lib --tests --no-fail-fast".to_string(),
            tool_version: None,
            cwd: "/tmp/repo".to_string(),
            exit_code: Some(101),
            started_at: "2026-01-01T00:00:00Z".to_string(),
            finished_at: "2026-01-01T00:00:01Z".to_string(),
            hard_fail_signatures: vec!["SIGABRT".to_string()],
            cache_key: None,
            target_sha: None,
            tree_state: None,
            executed_scope: None,
        }),
    }];

    generate_failures_summary(&summary_dir, &checks).expect("failures summary");
    let content = std::fs::read_to_string(summary_dir.join("FAILURES_SUMMARY.md")).expect("read");

    assert!(content.contains("1 test failed: tests::bad"));
    assert!(content.contains("### Failed Tests"));
    assert!(content.contains("`tests::bad` (src/lib.rs:42:5)"));
    assert!(!content.contains("Hard failure detected: SIGABRT"));
}

/// Two failing test binaries, the same test name failing in both.
fn two_binary_cargo_test_check() -> CheckResult {
    CheckResult {
        name: "Cargo test".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(1),
        output: "\
running 2 tests
test shared::name ... FAILED
test unit::bad ... FAILED

failures:

---- shared::name stdout ----
thread 'shared::name' (11) panicked at src/lib.rs:1:1:
x

failures:
    shared::name
    unit::bad

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s


running 1 test
test shared::name ... FAILED

failures:
    shared::name

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

"
        .to_string(),
        cached: false,
        provenance: None,
    }
}

#[test]
fn failures_summary_counts_failed_tests_across_test_binaries() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let summary_dir = tmp.path().join("00_summary");
    std::fs::create_dir_all(&summary_dir).expect("summary dir");

    generate_failures_summary(&summary_dir, &[two_binary_cargo_test_check()])
        .expect("failures summary");
    let content = std::fs::read_to_string(summary_dir.join("FAILURES_SUMMARY.md")).expect("read");

    assert!(content.contains("3 tests failed"), "{content}");
    assert!(
        content.contains("2 test binaries reported failures"),
        "the first binary's summary is not the run's total: {content}"
    );
    assert!(!content.contains("- **Hint:** test result: FAILED. 0 passed; 2 failed"));
    assert_eq!(content.matches("- `shared::name`").count(), 2, "{content}");
}

#[test]
fn gate_result_counts_failed_tests_across_test_binaries() {
    let tmp = tempfile::tempdir().expect("tempdir");
    generate_gate_results(tmp.path(), &[two_binary_cargo_test_check()]).expect("gate results");
    let result: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("cargo_test.result.json")).expect("read"),
    )
    .expect("json");
    assert_eq!(result["failed_test_count"], 3);
    assert_eq!(
        result["failed_tests"],
        serde_json::json!(["shared::name", "unit::bad", "shared::name"])
    );
}

fn timed_out_cargo_check() -> CheckResult {
    CheckResult {
        name: "Cargo check".to_string(),
        status: CheckStatus::Error,
        duration: Duration::from_secs(300),
        output: "timed out after 300s, no result: `cargo check --message-format=short`".to_string(),
        cached: false,
        provenance: Some(CheckProvenance {
            command: "cargo check --message-format=short".to_string(),
            tool_version: None,
            cwd: "/tmp/repo".to_string(),
            exit_code: None,
            started_at: "2026-01-01T00:00:00Z".to_string(),
            finished_at: "2026-01-01T00:05:00Z".to_string(),
            hard_fail_signatures: Vec::new(),
            cache_key: None,
            target_sha: None,
            tree_state: None,
            executed_scope: None,
        }),
    }
}

#[test]
fn failures_summary_says_a_timed_out_check_has_no_result() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let summary_dir = tmp.path().join("00_summary");
    std::fs::create_dir_all(&summary_dir).expect("summary dir");
    generate_failures_summary(&summary_dir, &[timed_out_cargo_check()]).expect("summary");
    let content = std::fs::read_to_string(summary_dir.join("FAILURES_SUMMARY.md")).expect("read");

    assert!(
        content.contains("**Command:** `cargo check --message-format=short`"),
        "{content}"
    );
    assert!(
        content.contains("Timed out after 300s, no result"),
        "{content}"
    );
    assert!(content.contains("Limit: 300s; command: cargo check --message-format=short"));
    assert!(!content.contains("<no command recorded>"));
    assert!(!content.contains("Exit code: None"));
}

/// A timed-out check's log holds the timeout statement first and then, clearly
/// labelled, what the command printed before the stop. The result, its status
/// and the failure parse are untouched by it.
#[test]
fn a_timed_out_check_log_appends_its_partial_output() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let check = timed_out_cargo_check();
    let partial = "--- stdout captured before the time limit (partial output, not a result) ---\n\
                   test result: FAILED. 0 passed; 3 failed\n";
    generate_gate_results_with_partial(tmp.path(), std::slice::from_ref(&check), &|name| {
        (name == check.name).then(|| partial.to_string())
    })
    .expect("gate results");
    let log = std::fs::read_to_string(tmp.path().join("cargo.log")).unwrap();
    assert!(log.starts_with(&check.output), "{log}");
    assert!(log.ends_with(partial), "{log}");
    let result: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("cargo.result.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(result["status"], "error");
    assert_eq!(result["timed_out_after_secs"], 300);
    assert!(result.get("failed_test_count").is_none());

    // A planning layer can translate the typed timeout to its own wording.
    // Preserve the saved streams without turning them into a test result.
    let mut translated = timed_out_cargo_check();
    translated.output = "cargo metadata timed out".to_string();
    generate_gate_results_with_partial(tmp.path(), &[translated], &|_| Some(partial.to_owned()))
        .expect("gate results");
    let log = std::fs::read_to_string(tmp.path().join("cargo.log")).unwrap();
    assert!(log.ends_with(partial), "{log}");
    let json = std::fs::read_to_string(tmp.path().join("cargo.result.json")).unwrap();
    assert!(!json.contains("3 failed"));

    // A successful check never gets partial text appended.
    let mut passed = timed_out_cargo_check();
    passed.status = CheckStatus::Passed;
    passed.output = "clean".to_string();
    generate_gate_results_with_partial(tmp.path(), &[passed], &|_| Some("x".to_string()))
        .expect("gate results");
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("cargo.log")).unwrap(),
        "clean"
    );
}

#[test]
fn gate_result_records_the_limit_of_a_timed_out_check() {
    let tmp = tempfile::tempdir().expect("tempdir");
    generate_gate_results(tmp.path(), &[timed_out_cargo_check()]).expect("gate results");
    let result: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("cargo.result.json")).expect("read"),
    )
    .expect("json");
    assert_eq!(result["timed_out_after_secs"], 300);
    assert_eq!(result["command"], "cargo check --message-format=short");
    assert!(result["exit_code"].is_null());
    assert_eq!(result["status"], "error");
    assert_eq!(result["class"], "FAIL");

    // Any other error has no limit to report.
    let mut crashed = timed_out_cargo_check();
    crashed.output = "cargo exited unexpectedly".to_string();
    generate_gate_results(tmp.path(), &[crashed]).expect("gate results");
    let result: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("cargo.result.json")).expect("read"),
    )
    .expect("json");
    assert!(result.get("timed_out_after_secs").is_none());
}

#[test]
fn root_cause_for_unlaunchable_mypy_reports_missing_tool() {
    // PV-02: when mypy could not be launched (uv spawn-fail), the root cause
    // must say "not installed", not parrot a phantom type error.
    let check = CheckResult {
        name: "Mypy".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(0),
        output:
            "error: Failed to spawn: `mypy`\n  Caused by: No such file or directory (os error 2)\n"
                .to_string(),
        cached: false,
        provenance: None,
    };

    let rc = extract_root_cause(&check).expect("root cause for failed mypy");
    assert_eq!(rc.cause, "mypy not installed / could not be launched");
    assert!(
        rc.hint.to_lowercase().contains("install mypy"),
        "hint should suggest installing mypy: {}",
        rc.hint
    );
}

#[test]
fn root_cause_for_real_mypy_type_errors_reports_found_summary() {
    // PV-02 regression guard: a genuine type-error run must keep the existing
    // "Found ..." cause, not be downgraded to a missing-tool message.
    let check = CheckResult {
        name: "Mypy".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(0),
        output: "src/x.py:3: error: Incompatible return value type\nFound 1 error in 1 file\n"
            .to_string(),
        cached: false,
        provenance: None,
    };

    let rc = extract_root_cause(&check).expect("root cause for failed mypy");
    assert!(
        rc.cause.starts_with("Found "),
        "cause should start with the mypy summary: {}",
        rc.cause
    );
}

#[test]
fn inline_findings_emits_one_sarif_result_per_cargo_audit_advisory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cargo_root = tmp.path().join("workspace-crate");
    std::fs::create_dir_all(&cargo_root).expect("cargo root dir");
    let checks = vec![CheckResult {
        name: "Cargo audit".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(1),
        output: sample_cargo_audit_output(),
        cached: false,
        provenance: Some(CheckProvenance {
            command: "cargo audit --json".to_string(),
            tool_version: None,
            cwd: cargo_root.display().to_string(),
            exit_code: Some(1),
            started_at: "2026-01-01T00:00:00Z".to_string(),
            finished_at: "2026-01-01T00:00:01Z".to_string(),
            hard_fail_signatures: vec![],
            cache_key: None,
            target_sha: None,
            tree_state: None,
            executed_scope: None,
        }),
    }];

    let summary =
        generate_inline_findings(tmp.path(), &checks, &[], None, None).expect("inline findings");
    assert_eq!(summary.status, "failed");
    assert_eq!(summary.findings_count, 2);
    assert_eq!(summary.dashboard_findings.len(), 3);
    assert!(summary.dashboard_findings.iter().any(|finding| {
        finding.check_id == "cargo_audit_baseline"
            && finding.message.contains("new=0")
            && finding.message.contains("pre-existing=2")
            && finding.message.contains("resolved=0")
            && finding.message.contains("unknown-baseline=0")
    }));

    let sarif_raw =
        std::fs::read_to_string(tmp.path().join("INLINE_FINDINGS.sarif")).expect("read");
    let sarif: serde_json::Value = serde_json::from_str(&sarif_raw).expect("parse sarif");
    let runs = sarif["runs"].as_array().expect("runs array");
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(
        run["tool"]["driver"]["name"].as_str(),
        Some("prview-inline")
    );
    let results = run["results"].as_array().expect("results array");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["ruleId"].as_str(), Some("RUSTSEC-2024-0001"));
    assert_eq!(results[0]["level"].as_str(), Some("error"));
    assert_eq!(
        results[0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"].as_str(),
        Some(cargo_root.join("Cargo.lock").to_string_lossy().as_ref())
    );
    assert_eq!(
        results[1]["locations"][0]["physicalLocation"]["region"]["startLine"].as_u64(),
        Some(1)
    );
    assert_eq!(results[1]["level"].as_str(), Some("warning"));
    assert!(
        results[0]["message"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("example-crate@0.3.1"))
    );
    // Verify fingerprints are present.
    assert!(
        results[0]["partialFingerprints"]["primaryLocationLineHash"]
            .as_str()
            .is_some(),
        "cargo audit findings should have fingerprints"
    );

    let rules = run["tool"]["driver"]["rules"]
        .as_array()
        .expect("rules array");
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0]["id"].as_str(), Some("RUSTSEC-2024-0001"));
}

#[test]
fn inline_findings_splits_semgrep_introduced_vs_preexisting() {
    // Two semgrep findings: one in a file touched by the PR (introduced),
    // one in an untouched file (preexisting). The SARIF run must carry an
    // explicit introduced_count / preexisting_count split, and each result
    // must be classified (TOOLING-08).
    let tmp = tempfile::tempdir().expect("tempdir");
    let semgrep_output = "\
┌──────────────────┐
│ 2 Code Findings  │
└──────────────────┘

    src/changed.rs
    ❯❱ rust.lang.security.audit.example.example
          A finding in a changed file.
          Details: https://sg.run/aaaa

          10┆ let x = touched();

    src/untouched.rs
    ❯❱ rust.lang.security.audit.example.example
          A finding in an untouched file.
          Details: https://sg.run/bbbb

          20┆ let y = inherited();
"
    .to_string();
    let checks = vec![CheckResult {
        name: "Semgrep scan".to_string(),
        status: CheckStatus::Warnings,
        duration: Duration::from_secs(1),
        output: semgrep_output,
        cached: false,
        provenance: None,
    }];
    let diffs = vec![Diff {
        target: "feature".to_string(),
        base: "main".to_string(),
        target_commit_id: "abc123".to_string(),
        base_commit_id: "def456".to_string(),
        files: vec![FileChange {
            path: "src/changed.rs".to_string(),
            status: FileStatus::Modified,
            additions: 1,
            deletions: 0,
        }],
        stats: DiffStats {
            files_changed: 1,
            additions: 1,
            deletions: 0,
            copied: 0,
        },
        commits: vec![],
    }];

    generate_inline_findings(tmp.path(), &checks, &diffs, None, None).expect("inline findings");

    let sarif_raw =
        std::fs::read_to_string(tmp.path().join("INLINE_FINDINGS.sarif")).expect("read");
    let sarif: serde_json::Value = serde_json::from_str(&sarif_raw).expect("parse sarif");
    let runs = sarif["runs"].as_array().expect("runs array");
    assert_eq!(runs.len(), 1, "inline SARIF is aggregated into one run");

    let run = &runs[0];
    assert_eq!(
        run["tool"]["driver"]["name"].as_str(),
        Some("prview-inline")
    );

    let rules = run["tool"]["driver"]["rules"]
        .as_array()
        .expect("rules array");
    let semgrep_summary = rules
        .iter()
        .find(|r| r["id"].as_str() == Some("prview.summary.semgrep"))
        .expect("semgrep summary rule");
    let props = &semgrep_summary["properties"];
    assert_eq!(
        props["introduced_count"].as_u64(),
        Some(1),
        "one finding is in the diff"
    );
    assert_eq!(
        props["preexisting_count"].as_u64(),
        Some(1),
        "one finding is inherited"
    );

    let results = run["results"].as_array().expect("results array");
    let introduced = results
        .iter()
        .find(|r| r["properties"]["classification"].as_str() == Some("introduced"))
        .expect("an introduced result");
    assert_eq!(
        introduced["locations"][0]["physicalLocation"]["artifactLocation"]["uri"].as_str(),
        Some("src/changed.rs")
    );
    assert!(
        results
            .iter()
            .any(|r| r["properties"]["classification"].as_str() == Some("preexisting")),
        "a preexisting result must be present"
    );
}

#[test]
fn inline_findings_skips_geiger_metric_header_lines() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let checks = vec![CheckResult {
        name: "Cargo geiger".to_string(),
        status: CheckStatus::Warnings,
        duration: std::time::Duration::from_secs(1),
        output: "\
Metric output format: x/y=z%
3/15 unsafe functions in 2 crates
crate foo uses unsafe via transitive dependency
"
        .to_string(),
        cached: false,
        provenance: None,
    }];

    let summary =
        generate_inline_findings(tmp.path(), &checks, &[], None, None).expect("inline findings");
    assert_eq!(summary.findings_count, 1);
    assert_eq!(
        summary.dashboard_findings[0].message,
        "crate foo uses unsafe via transitive dependency"
    );

    let sarif_raw =
        std::fs::read_to_string(tmp.path().join("INLINE_FINDINGS.sarif")).expect("read");
    let sarif: serde_json::Value = serde_json::from_str(&sarif_raw).expect("parse sarif");
    let runs = sarif["runs"].as_array().expect("runs array");
    let run = runs
        .iter()
        .find(|r| r["tool"]["driver"]["name"].as_str() == Some("prview-inline"))
        .expect("should have inline fallback run");
    let message = run["results"][0]["message"]["text"]
        .as_str()
        .expect("sarif message");
    assert!(message.contains("crate foo uses unsafe via transitive dependency"));
    assert!(!message.contains("Metric output format"));
}

#[test]
fn pr_review_summarizes_cargo_audit_without_dumping_json() {
    let diffs = vec![Diff {
        target: "feature".to_string(),
        base: "main".to_string(),
        target_commit_id: "abc123".to_string(),
        base_commit_id: "def456".to_string(),
        files: vec![FileChange {
            path: "Cargo.lock".to_string(),
            status: FileStatus::Modified,
            additions: 4,
            deletions: 2,
        }],
        stats: DiffStats {
            files_changed: 1,
            additions: 4,
            deletions: 2,
            copied: 0,
        },
        commits: vec![],
    }];
    let checks = vec![CheckResult {
        name: "Cargo audit".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(1),
        output: sample_cargo_audit_output(),
        cached: false,
        provenance: None,
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("30_context")).expect("context dir");
    std::fs::write(
        tmp.path().join("30_context/cargo-tree.txt"),
        sample_cargo_tree_output(),
    )
    .expect("cargo tree");
    let config = create_test_config(PolicyConfig::default());

    generate_pr_review(
        tmp.path(),
        &config,
        &diffs,
        &checks,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        None,
    )
    .expect("pr review");

    let content = std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read");
    assert!(content.contains("## Review Findings"));
    assert!(content.contains("dependency security issue in `Cargo.lock`"));
    assert!(
        content.contains("Advisory summary: 2 security advisories affecting 2 locked dependencies")
    );
    assert!(content.contains("RUSTSEC-2024-0001, RUSTSEC-2024-0002"));
    assert!(content.contains("Dependency paths:"));
    assert!(content.contains("Full advisory list: `00_summary/FAILURES_SUMMARY.md`"));
    assert!(content.contains("Per-advisory SARIF: `30_context/INLINE_FINDINGS.sarif`"));
    assert!(content.contains("Detailed advisory breakdown is intentionally deduplicated here"));
    assert!(content.contains("rmcp-memex v0.1.0 (/workspace/rmcp-memex) -> example-crate v0.3.1"));
    assert!(!content.contains("Key advisories:"));
    assert!(!content.contains("Unsound transmute in example crate"));
    assert!(!content.contains("\"vulnerabilities\""));
    assert!(!content.contains("\"list\""));
}

#[test]
fn cargo_audit_informational_summary_extracts_unmaintained_warnings() {
    let output = r#"{"vulnerabilities":{"found":false,"count":0,"list":[]},"warnings":{"unmaintained":[{"kind":"unmaintained","package":{"name":"paste","version":"1.0.15"},"advisory":{"id":"RUSTSEC-2024-0436"}}]}}"#;
    let summary = cargo_audit_informational_summary(output);
    assert!(summary.is_some(), "should detect informational warnings");
    let s = summary.unwrap();
    assert!(s.contains("paste"), "should mention the package");
    assert!(s.contains("unmaintained"), "should mention the kind");
    assert!(
        s.contains("1 informational advisory"),
        "should count correctly"
    );
}

#[test]
fn cargo_audit_informational_summary_returns_none_for_clean_output() {
    let output = r#"{"vulnerabilities":{"found":false,"count":0,"list":[]},"warnings":{}}"#;
    assert!(
        cargo_audit_informational_summary(output).is_none(),
        "no warnings → None"
    );
}

#[test]
fn pr_review_surfaces_cargo_audit_informational_warnings_when_check_passes() {
    let audit_output = r#"{"vulnerabilities":{"found":false,"count":0,"list":[]},"warnings":{"unmaintained":[{"kind":"unmaintained","package":{"name":"paste","version":"1.0.15"},"advisory":{"id":"RUSTSEC-2024-0436"}}]}}"#;
    let diffs = vec![Diff {
        target: "feature".to_string(),
        base: "main".to_string(),
        target_commit_id: "abc123".to_string(),
        base_commit_id: "def456".to_string(),
        files: vec![],
        stats: DiffStats {
            files_changed: 0,
            additions: 0,
            deletions: 0,
            copied: 0,
        },
        commits: vec![],
    }];
    let checks = vec![CheckResult {
        name: "Cargo audit".to_string(),
        status: CheckStatus::Passed,
        duration: Duration::from_secs(1),
        output: audit_output.to_string(),
        cached: false,
        provenance: None,
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("30_context")).expect("context dir");
    let config = create_test_config(PolicyConfig::default());

    generate_pr_review(
        tmp.path(),
        &config,
        &diffs,
        &checks,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        None,
    )
    .expect("pr review");

    let content = std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read");
    assert!(
        content.contains("Cargo audit note:"),
        "should surface informational note"
    );
    assert!(content.contains("paste"), "should mention the package");
    assert!(
        content.contains("unmaintained"),
        "should mention the advisory kind"
    );
    // Should NOT show Review Findings section (check passed)
    assert!(
        !content.contains("## Review Findings"),
        "no review findings for passing check"
    );
}

#[test]
fn is_test_file_detects_common_patterns() {
    // Rust
    assert!(is_test_file("src/foo_test.rs"));
    assert!(is_test_file("tests/integration.rs"));
    assert!(is_test_file("src/tests/unit.rs"));

    // Python
    assert!(is_test_file("tests/test_main.py"));
    assert!(is_test_file("src/test_utils.py"));
    assert!(is_test_file("hooks/pre_commit-selftest.py"));
    assert!(is_test_file("hooks/pre_commit_selftest.py"));

    // Shell
    assert!(is_test_file("scripts/installer-selftest.sh"));
    assert!(is_test_file("scripts/installer_selftest.sh"));

    // JS/TS
    assert!(is_test_file("src/App.test.tsx"));
    assert!(is_test_file("lib/utils.spec.ts"));
    assert!(is_test_file("src/__tests__/foo.ts"));

    // Non-test files
    assert!(!is_test_file("src/main.rs"));
    assert!(!is_test_file("src/lib.rs"));
    assert!(!is_test_file("scripts/installer.sh"));
    assert!(!is_test_file("package.json"));
}

#[test]
fn compute_diff_stat_parses_patch() {
    let patch = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,5 @@
+use foo;
+use bar;
 fn main() {
-    old_line();
+    new_line();
 }
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,3 @@
+pub mod new_mod;
 pub fn lib_fn() {}
";
    let stats = compute_diff_stat(patch);
    assert_eq!(stats.len(), 2);
    assert_eq!(stats[0].0, "src/main.rs");
    assert_eq!(stats[0].1, 3); // +use foo, +use bar, +new_line
    assert_eq!(stats[0].2, 1); // -old_line
    assert_eq!(stats[1].0, "src/lib.rs");
    assert_eq!(stats[1].1, 1);
    assert_eq!(stats[1].2, 0);
}

#[test]
fn compute_diff_stat_handles_mnemonic_prefixes() {
    let patch = "\
diff --git c/src/hooks/audio.rs c/src/hooks/audio.rs
new file mode 100644
--- /dev/null
+++ c/src/hooks/audio.rs
@@ -0,0 +1,2 @@
+pub fn a() {}
+pub fn b() {}
diff --git i/src/old.rs w/src/new.rs
similarity index 80%
rename from src/old.rs
rename to src/new.rs
--- i/src/old.rs
+++ w/src/new.rs
@@ -1 +1 @@
-old();
+new();
";
    let stats = compute_diff_stat(patch);
    assert_eq!(
        stats,
        vec![
            ("src/hooks/audio.rs".to_string(), 2, 0),
            ("src/new.rs".to_string(), 1, 1),
        ]
    );
}

#[test]
fn compute_diff_stat_handles_quoted_utf8_mixed_rename_and_no_prefix() {
    let patch = "\
diff --git \"a/src/za\\305\\274\\303\\263\\305\\202\\304\\207.rs\" \"b/src/za\\305\\274\\303\\263\\305\\202\\304\\207.rs\"
--- \"a/src/za\\305\\274\\303\\263\\305\\202\\304\\207.rs\"
+++ \"b/src/za\\305\\274\\303\\263\\305\\202\\304\\207.rs\"
@@ -1 +1,2 @@
 pub fn a() {}
+pub fn b() {}
diff --git a/old file.rs \"b/new\\tfile.rs\"
similarity index 90%
rename from old file.rs
rename to new\\tfile.rs
--- a/old file.rs
+++ \"b/new\\tfile.rs\"
@@ -1 +1 @@
-old();
+new();
diff --git \"a/old\\tdir/file.rs\" b/new dir/file.rs
similarity index 90%
--- \"a/old\\tdir/file.rs\"
+++ b/new dir/file.rs
@@ -1 +1,2 @@
 keep();
+added();
diff --git a/old file.rs \"b/trailing \"
--- a/old file.rs
+++ \"b/trailing \"
@@ -0,0 +1 @@
+pub fn trailing() {}
diff --git src/app.rs src/app.rs
--- src/app.rs
+++ src/app.rs
@@ -1 +1,2 @@
 fn main() {}
+fn extra() {}
diff --git src/my file.rs src/my file.rs
--- src/my file.rs
+++ src/my file.rs
@@ -1 +1 @@
-a();
+b();
diff --git src/old_mod.rs src/new_mod.rs
--- src/old_mod.rs
+++ src/new_mod.rs
@@ -1 +1 @@
-old_mod();
+new_mod();
diff --git \"src/za\\305\\274.rs\" \"src/za\\305\\274.rs\"
--- \"src/za\\305\\274.rs\"
+++ \"src/za\\305\\274.rs\"
@@ -0,0 +1 @@
+pub fn pl() {}
diff --git src/old file.rs \"src/new\\tfile.rs\"
--- src/old file.rs
+++ \"src/new\\tfile.rs\"
@@ -1 +1 @@
-x();
+y();
";
    let stats = compute_diff_stat(patch);
    assert_eq!(
        stats,
        vec![
            ("src/zażółć.rs".to_string(), 1, 0),
            ("new\tfile.rs".to_string(), 1, 1),
            ("new dir/file.rs".to_string(), 1, 0),
            ("trailing ".to_string(), 1, 0),
            ("src/app.rs".to_string(), 1, 0),
            ("src/my file.rs".to_string(), 1, 1),
            ("src/new_mod.rs".to_string(), 1, 1),
            ("src/zaż.rs".to_string(), 1, 0),
            ("src/new\tfile.rs".to_string(), 1, 1),
        ]
    );
}

#[test]
fn extract_file_line_handles_all_documented_formats() {
    // Python/mypy: path/file.py:27: error
    assert_eq!(
        extract_file_line_from_output("src/lib.py:27: error: something"),
        Some(("src/lib.py".to_string(), 27))
    );
    // Rust compiler: --> path/file.rs:42:5
    assert_eq!(
        extract_file_line_from_output("  --> src/lib.rs:42:5"),
        Some(("src/lib.rs".to_string(), 42))
    );
    // Rust compiler without column: --> path/file.rs:42
    assert_eq!(
        extract_file_line_from_output("  --> src/lib.rs:42"),
        Some(("src/lib.rs".to_string(), 42))
    );
    // TypeScript tsc: path/file.ts(27,5): error
    assert_eq!(
        extract_file_line_from_output("src/foo.ts(27,5): error TS2345"),
        Some(("src/foo.ts".to_string(), 27))
    );
    // Single file at root via --> branch
    assert_eq!(
        extract_file_line_from_output("  --> lib.rs:10:1"),
        Some(("lib.rs".to_string(), 10))
    );
    // No file:line pattern
    assert_eq!(extract_file_line_from_output("All checks passed"), None);
    // Bare word with colon (no path separator) should NOT match
    assert_eq!(
        extract_file_line_from_output("error: something went wrong"),
        None
    );
    // Regression: a minified-JS fragment whose tail looks like `path:line`
    // (Semgrep over dagre.min.js) must NOT be scraped as a file location.
    assert_eq!(
        extract_file_line_from_output(
            "sted=nested[key]}return object}module.exports=baseSet},{\"./_assignValue\":75"
        ),
        None
    );
}

#[test]
fn is_packaging_junk_matches_os_cruft() {
    assert!(is_packaging_junk(Path::new("run/.DS_Store")));
    assert!(is_packaging_junk(Path::new("Thumbs.db")));
    assert!(!is_packaging_junk(Path::new("report.json")));
    assert!(!is_packaging_junk(Path::new("10_diff/full.patch")));
}

#[test]
fn is_pathish_candidate_rejects_code_fragments() {
    assert!(is_pathish_candidate("src/lib.rs"));
    assert!(is_pathish_candidate("editors/vscode/src/client.ts"));
    // No path separator.
    assert!(!is_pathish_candidate("error"));
    // Embedded code punctuation.
    assert!(!is_pathish_candidate(
        "sted=nested[key]}return object}module.exports=baseSet},{\"./_assignValue\""
    ));
    // Bracket notation alone (array indexing) is a code fragment, not a path
    // (PR #10 review by @gemini-code-assist).
    assert!(!is_pathish_candidate("nested[key]/module"));
    // Whitespace.
    assert!(!is_pathish_candidate("a/b c"));
}

#[test]
fn ai_index_coverage_signal_says_not_measured_for_zero_of_zero() {
    use crate::artifacts::signal::COVERAGE_NOT_MEASURED;
    use crate::git::DiffStats;

    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();
    let config = create_test_config(PolicyConfig::default());
    let diffs = vec![Diff {
        base: "main".to_string(),
        target: "feat/x".to_string(),
        base_commit_id: "aaa".to_string(),
        target_commit_id: "bbb".to_string(),
        files: vec![],
        stats: DiffStats {
            files_changed: 0,
            additions: 0,
            deletions: 0,
            copied: 0,
        },
        commits: vec![],
    }];

    let empty = CoverageDelta {
        total_source: 0,
        covered_count: 0,
        pct: None,
        uncovered: vec![],
        covered: vec![],
        non_code_count: 0,
        ghost_tests: vec![],
    };
    generate_ai_index(out, &config, &diffs, &[], &empty).expect("ai index");
    let index = std::fs::read_to_string(out.join("AI_INDEX.md")).expect("AI_INDEX.md");
    assert!(
        index.contains(&format!(
            "Test-change matching: 0/0 changed code files ({COVERAGE_NOT_MEASURED}; heuristic, not execution coverage)"
        )),
        "0/0 must be labelled not-measured, got:\n{index}"
    );
    assert!(
        !index.contains("(100%)"),
        "0/0 must never render as 100%, got:\n{index}"
    );

    // 0/N stays a real 0% measurement.
    let measured = CoverageDelta {
        total_source: 4,
        covered_count: 0,
        pct: Some(0),
        uncovered: vec![],
        covered: vec![],
        non_code_count: 0,
        ghost_tests: vec![],
    };
    generate_ai_index(out, &config, &diffs, &[], &measured).expect("ai index");
    let index = std::fs::read_to_string(out.join("AI_INDEX.md")).expect("AI_INDEX.md");
    assert!(
        index.contains(
            "Test-change matching: 0/4 changed code files (0%; heuristic, not execution coverage)"
        ),
        "0/N must render as 0%, got:\n{index}"
    );
    assert!(!index.contains(COVERAGE_NOT_MEASURED));
}

#[test]
fn an_unavailable_loctree_says_why_in_the_check_row() {
    use crate::heuristics::HeuristicsResult;
    let mut config = create_test_config(PolicyConfig::default());
    config.run_heuristics = true;
    let heuristics = HeuristicsResult::default();
    let ledger = crate::ledger::TaskLedger::new();
    ledger.record_heuristics_failure(
        "loctree analysis unavailable (snapshot load/create failed): loctree worker timed out after 120s".to_string(),
    );
    let check =
        build_heuristics_check_with_reason(Some(&heuristics), &config, ledger.heuristics_failure());
    assert_eq!(check.status, CheckStatus::Skipped);
    assert_eq!(
        check.output,
        "heuristics unavailable: loctree analysis unavailable (snapshot load/create failed): loctree worker timed out after 120s"
    );
    // A different run must not inherit the first run's cause.
    let fresh = crate::ledger::TaskLedger::new();
    let check =
        build_heuristics_check_with_reason(Some(&heuristics), &config, fresh.heuristics_failure());
    assert_eq!(check.output, "heuristics unavailable");
}

#[test]
fn ai_index_names_the_preexisting_downgrade_of_inline_findings() {
    let render = |inline: serde_json::Value| {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out = tmp.path();
        std::fs::create_dir_all(out.join("00_summary")).expect("summary dir");
        std::fs::write(
            out.join("00_summary/MERGE_GATE.json"),
            serde_json::json!({
                "decision": {"verdict": "CONDITIONAL", "decision_reason": "r", "allow_merge": false},
                "inline_findings": inline,
            })
            .to_string(),
        )
        .expect("gate");
        let config = create_test_config(PolicyConfig::default());
        let coverage = CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        };
        generate_ai_index(out, &config, &[], &[], &coverage).expect("ai index");
        std::fs::read_to_string(out.join("AI_INDEX.md")).expect("AI_INDEX.md")
    };

    let downgraded = render(serde_json::json!({
        "status": "failed", "effective_class": "PASS", "findings_count": 33,
        "introduced_count": 0, "preexisting_count": 33,
    }));
    assert!(
        downgraded.contains(
            "- Inline findings: 33 (0 introduced, 33 pre-existing) — raw status `failed`, effective `PASS` after the pre-existing downgrade"
        ),
        "{downgraded}"
    );
    assert!(!downgraded.contains("`failed` (`PASS`)"));

    // No pre-existing finding: the row must not credit a downgrade.
    let notes_only = render(serde_json::json!({
        "status": "failed", "effective_class": "PASS", "findings_count": 2,
        "introduced_count": 0, "preexisting_count": 0,
    }));
    assert!(
        notes_only.contains("raw status `failed`, effective `PASS`\n"),
        "{notes_only}"
    );
    assert!(
        !notes_only.contains("pre-existing downgrade"),
        "{notes_only}"
    );

    // A class that agrees with the raw status keeps the compact row.
    let failing = render(serde_json::json!({
        "status": "failed", "effective_class": "FAIL", "findings_count": 3,
        "introduced_count": 3, "preexisting_count": 0,
    }));
    assert!(
        failing.contains("- Inline findings: `failed` (`FAIL`)"),
        "{failing}"
    );
}

#[test]
fn generate_ai_index_writes_reading_order_and_verdict() {
    use crate::git::DiffStats;

    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();
    std::fs::create_dir_all(out.join("00_summary")).expect("summary dir");
    std::fs::write(
            out.join("00_summary/MERGE_GATE.json"),
            r#"{"target":"feat/x","decision":{"verdict":"CONDITIONAL","decision_reason":"2 checks failed","allow_merge":true}}"#,
        )
        .expect("gate");
    std::fs::write(out.join("report.json"), "{}").expect("report");
    std::fs::write(out.join("review.html"), "<html></html>").expect("review html");
    std::fs::write(out.join("dashboard.html"), "<html></html>").expect("dashboard");

    let config = create_test_config(PolicyConfig::default());
    let diffs = vec![Diff {
        base: "main".to_string(),
        target: "feat/x".to_string(),
        base_commit_id: "aaa".to_string(),
        target_commit_id: "bbb".to_string(),
        files: vec![],
        stats: DiffStats {
            files_changed: 0,
            additions: 0,
            deletions: 0,
            copied: 0,
        },
        commits: vec![],
    }];
    let coverage = CoverageDelta {
        total_source: 0,
        covered_count: 0,
        pct: None,
        uncovered: vec![],
        covered: vec![],
        non_code_count: 0,
        ghost_tests: vec![],
    };

    generate_ai_index(out, &config, &diffs, &[], &coverage).expect("ai index");

    let index = std::fs::read_to_string(out.join("AI_INDEX.md")).expect("AI_INDEX.md exists");
    assert!(index.contains("# AI Review Index"));
    assert!(index.contains("## Recommended reading order"));
    assert!(index.contains("CONDITIONAL"));
    assert!(index.contains("feat/x"));
    // Lists artifacts that exist.
    assert!(index.contains("00_summary/MERGE_GATE.json"));
    assert!(index.contains("report.json"));
    assert!(!index.contains("review.html"));
    // The HTML dashboard is a key human artifact and is listed when present
    // (PR #10 review by @gemini-code-assist).
    assert!(index.contains("dashboard.html"));
    // Never points at an artifact that was not produced.
    assert!(!index.contains("30_context/DEPS_DELTA.json"));
}

#[test]
fn ai_index_pr_line_renders_url_number_both_and_neither_without_changing_range() {
    use crate::git::DiffStats;

    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();
    let diffs = vec![Diff {
        base: "main".to_string(),
        target: "deadbeef1234567890abcdef".to_string(),
        base_commit_id: "11112222333344445555".to_string(),
        target_commit_id: "deadbeef1234567890abcdef".to_string(),
        files: vec![],
        stats: DiffStats {
            files_changed: 0,
            additions: 0,
            deletions: 0,
            copied: 0,
        },
        commits: vec![],
    }];
    let coverage = CoverageDelta {
        total_source: 0,
        covered_count: 0,
        pct: None,
        uncovered: vec![],
        covered: vec![],
        non_code_count: 0,
        ghost_tests: vec![],
    };

    let url = "https://github.com/vetcoders/prview-rs/pull/86";
    let cases = [
        (None, Some(url), format!("- PR: {url}")),
        (Some(86), None, "- PR: 86".to_string()),
        (Some(86), Some(url), format!("- PR: 86 ({url})")),
        (None, None, "- PR: not queried".to_string()),
        (None, Some("   "), "- PR: not queried".to_string()),
        (Some(86), Some(""), "- PR: 86".to_string()),
    ];

    for (pr_number, pr_url, expected_pr_line) in cases {
        let mut config = create_test_config(PolicyConfig::default());
        config.pr_number = pr_number;
        config.pr_url = pr_url.map(str::to_string);

        generate_ai_index(out, &config, &diffs, &[], &coverage).expect("ai index");
        let index = std::fs::read_to_string(out.join("AI_INDEX.md")).expect("AI_INDEX.md");

        let pr_line = index
            .lines()
            .find(|line| line.starts_with("- PR:"))
            .expect("AI_INDEX.md must include a - PR: line");
        assert_eq!(pr_line, expected_pr_line);
        if pr_url.is_some_and(|raw| !raw.trim().is_empty()) {
            assert_ne!(pr_line, "- PR: not queried");
        }
        assert!(index.contains("- Base: `main` (`111122223333`)"));
        assert!(index.contains("- Head: `deadbeef1234567890abcdef`"));
        assert!(index.contains("- Reviewed range: `111122223333`...`deadbeef1234`"));
    }
}

#[test]
fn ai_index_sanitize_pr_url_handles_valid_whitespace_and_control_chars() {
    let clean = "https://github.com/vetcoders/prview-rs/pull/94";

    // Positive cases: clean URL and surrounding whitespace / trailing newline.
    assert_eq!(sanitize_pr_url(Some(clean)), Some(clean));
    assert_eq!(
        sanitize_pr_url(Some(&format!("  {clean}\r\n"))),
        Some(clean)
    );
    assert_eq!(pr_display(None, Some(&format!(" {clean}\n"))), clean);
    assert_eq!(
        pr_display(Some(94), Some(&format!("  {clean}  "))),
        format!("94 ({clean})")
    );

    // Negative cases: empty, whitespace-only, embedded CR/LF, NUL, ESC, tab,
    // DEL, C1 controls, and Unicode line/paragraph separators.
    let rejected = [
        "",
        "   ",
        "\t\r\n  ",
        "https://github.com/vetcoders/prview-rs/pull/94\n## Injected",
        "https://github.com/vetcoders/prview-rs/pull/94\rHEAD: fake (0000)",
        "https://github.com/vetcoders/prview-rs/pull/94\r\nBASE: fake",
        "https://github.com/vetcoders/prview-rs/pull/94\x00",
        "\x1b[31mhttps://github.com/vetcoders/prview-rs/pull/94",
        "https://github.com/vetcoders/prview-rs/pull/94\tmore",
        "https://github.com/vetcoders/prview-rs/pull/94\x7f",
        "https://github.com/vetcoders/prview-rs/pull/94\u{0085}next",
        "https://github.com/vetcoders/prview-rs/pull/94\u{2028}injected",
        "https://github.com/vetcoders/prview-rs/pull/94\u{2029}injected",
    ];

    assert_eq!(sanitize_pr_url(None), None);
    for raw in rejected {
        assert_eq!(
            sanitize_pr_url(Some(raw)),
            None,
            "expected pr_url {raw:?} to be rejected"
        );
        assert_eq!(
            pr_display(None, Some(raw)),
            "not queried",
            "expected pr_display without number to report no query for {raw:?}"
        );
        assert_eq!(
            pr_display(Some(94), Some(raw)),
            "94",
            "expected pr_display with number to drop tainted url {raw:?}"
        );
    }
}

#[test]
fn ai_index_and_pr_metadata_sanitize_pr_url_consistently() {
    use crate::git::DiffStats;

    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();
    let diffs = vec![Diff {
        base: "main".to_string(),
        target: "deadbeef1234567890abcdef".to_string(),
        base_commit_id: "11112222333344445555".to_string(),
        target_commit_id: "deadbeef1234567890abcdef".to_string(),
        files: vec![],
        stats: DiffStats {
            files_changed: 0,
            additions: 0,
            deletions: 0,
            copied: 0,
        },
        commits: vec![],
    }];
    let coverage = CoverageDelta {
        total_source: 0,
        covered_count: 0,
        pct: None,
        uncovered: vec![],
        covered: vec![],
        non_code_count: 0,
        ghost_tests: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "deadbeef1234567890abcdef".to_string(),
        commit_id: "deadbeef1234567890abcdef".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "main".to_string(),
        commit_id: "11112222333344445555".to_string(),
        is_remote: false,
    }];

    let clean = "https://github.com/vetcoders/prview-rs/pull/94";
    let cases: &[(&str, Option<&str>)] = &[
        (
            "  https://github.com/vetcoders/prview-rs/pull/94\r\n",
            Some(clean),
        ),
        ("   ", None),
        ("\t\n\r", None),
        (
            "https://github.com/vetcoders/prview-rs/pull/94\n## Injected\nHEAD: fake (0000)",
            None,
        ),
        (
            "https://github.com/vetcoders/prview-rs/pull/94\rBASE: fake",
            None,
        ),
        (
            "https://github.com/vetcoders/prview-rs/pull/94\x00evil",
            None,
        ),
    ];

    for (raw_url, expected) in cases {
        let mut config = create_test_config(PolicyConfig::default());
        config.pr_number = None;
        config.pr_url = Some((*raw_url).to_string());

        generate_ai_index(out, &config, &diffs, &[], &coverage).expect("ai index");
        generate_metadata(out, &config, &diffs, &[], &resolved_target).expect("pr-metadata");
        generate_git_meta(out, &config, &resolved_target, &resolved_bases).expect("git_meta");

        let index = std::fs::read_to_string(out.join("AI_INDEX.md")).expect("AI_INDEX.md");
        let metadata =
            std::fs::read_to_string(out.join("pr-metadata.txt")).expect("pr-metadata.txt");
        let git_meta = std::fs::read_to_string(out.join("git_meta.txt")).expect("git_meta.txt");

        let pr_line = index
            .lines()
            .find(|line| line.starts_with("- PR:"))
            .expect("AI_INDEX.md must contain - PR:");
        let metadata_pr_line = metadata
            .lines()
            .find(|line| line.starts_with("PR_URL:"))
            .expect("pr-metadata.txt must contain PR_URL:");

        match expected {
            Some(expected_url) => {
                assert_eq!(pr_line, format!("- PR: {expected_url}"));
                assert_eq!(metadata_pr_line, format!("PR_URL: {expected_url}"));
                assert!(
                    git_meta
                        .lines()
                        .any(|line| line == format!("pr_url: {expected_url}"))
                );
            }
            None => {
                assert_eq!(pr_line, "- PR: not queried");
                assert_eq!(metadata_pr_line, "PR_URL: not queried");
                assert!(!git_meta.lines().any(|line| line.starts_with("pr_url:")));
            }
        }

        for content in [&index, &metadata, &git_meta] {
            assert!(!content.contains("## Injected"));
            assert!(!content.contains("HEAD: fake"));
            assert!(!content.contains("BASE: fake"));
            assert!(!content.contains('\x00'));
        }
    }
}

#[test]
fn standard_review_html_is_generated_from_pack_markdown() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();
    fs::create_dir_all(out.join("00_summary")).unwrap();
    fs::write(
        out.join("00_summary/MERGE_GATE.json"),
        r#"{"decision":{"verdict":"HOLD","decision_reason":"review required"}}"#,
    )
    .unwrap();
    fs::write(
        out.join("00_summary/MERGE_GATE.md"),
        "# Merge Gate\n\nHold.\n",
    )
    .unwrap();
    fs::write(
        out.join("00_summary/FAILURES_SUMMARY.md"),
        "# Failures\n\n- cargo test failed\n",
    )
    .unwrap();
    fs::write(
        out.join("REVIEW_SUMMARY.md"),
        "# PR Review Summary\n\n## Gate Decision\n\n**Verdict:** `HOLD`\n",
    )
    .unwrap();
    fs::write(out.join("AI_INDEX.md"), "# AI Review Index\n").unwrap();
    fs::write(out.join("dashboard.html"), "<html></html>").unwrap();

    generate_standard_review_html(out).unwrap();

    let html = fs::read_to_string(out.join("review.html")).unwrap();
    assert!(html.contains("prview standard review"));
    assert!(html.contains("HOLD"));
    assert!(html.contains("review required"));
    assert!(html.contains("dashboard.html"));
    assert!(html.contains("cargo test failed"));
}

#[test]
fn review_html_renders_the_gate_verdict_verbatim() {
    // A verdict the gate could not reach is not a pass. The standard export
    // must repeat exactly what the canonical gate decided and must never
    // upgrade an absent or unavailable verdict into a passing badge.
    for (verdict, expected_class) in [
        ("ALLOW", "v-pass"),
        ("BLOCK", "v-block"),
        ("CONDITIONAL", "v-warn"),
        ("HOLD", "v-hold"),
        ("UNAVAILABLE", "v-hold"),
        ("NOT_RUN", "v-hold"),
        ("SKIPPED", "v-hold"),
        ("UNKNOWN", "v-hold"),
    ] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out = tmp.path();
        fs::create_dir_all(out.join("00_summary")).expect("create 00_summary");
        fs::write(
            out.join("00_summary/MERGE_GATE.json"),
            format!(
                r#"{{"decision":{{"verdict":"{verdict}","decision_reason":"recorded reason"}}}}"#
            ),
        )
        .expect("write MERGE_GATE.json");

        generate_standard_review_html(out).expect("generate_standard_review_html");
        let html = fs::read_to_string(out.join("review.html")).expect("read review.html");

        assert!(
            html.contains(&format!(
                r#"<span class="badge {expected_class}">{verdict}</span>"#
            )),
            "`{verdict}` must render verbatim with class `{expected_class}`"
        );
        if expected_class != "v-pass" {
            assert!(
                !html.contains(r#"<span class="badge v-pass">"#),
                "`{verdict}` must not be rendered as a passing verdict"
            );
        }
    }
}

#[test]
fn review_html_states_a_missing_gate_instead_of_assuming_one() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();

    generate_standard_review_html(out).expect("generate_standard_review_html");
    let html = fs::read_to_string(out.join("review.html")).expect("read review.html");

    assert!(
        html.contains(r#"<span class="badge v-hold">UNKNOWN</span>"#),
        "a missing MERGE_GATE.json is an unknown verdict, not a pass"
    );
    assert!(
        html.contains("No gate reason recorded"),
        "the export must say the reason is missing"
    );
}

#[test]
fn changed_tests_filters_correctly() {
    use crate::git::{DiffStats, FileChange, FileStatus};

    let diffs = vec![Diff {
        base: "main".to_string(),
        target: "feature".to_string(),
        base_commit_id: "aaa".to_string(),
        target_commit_id: "bbb".to_string(),
        files: vec![
            FileChange {
                path: "src/lib.rs".to_string(),
                status: FileStatus::Modified,
                additions: 10,
                deletions: 5,
            },
            FileChange {
                path: "tests/integration.rs".to_string(),
                status: FileStatus::Added,
                additions: 80,
                deletions: 0,
            },
            FileChange {
                path: "src/App.test.tsx".to_string(),
                status: FileStatus::Modified,
                additions: 3,
                deletions: 2,
            },
        ],
        stats: DiffStats {
            files_changed: 3,
            additions: 63,
            deletions: 7,
            copied: 0,
        },
        commits: vec![],
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_changed_tests(&diffs, tmp.path()).expect("changed tests");
    let content = std::fs::read_to_string(tmp.path().join("changed-tests.txt")).expect("read");
    assert!(content.contains("tests/integration.rs"));
    assert!(content.contains("src/App.test.tsx"));
    assert!(!content.contains("src/lib.rs"));
}

#[test]
fn selftest_and_shell_scripts_flow_through_changed_tests_coverage_and_pr_review() {
    use crate::git::{DiffStats, FileChange, FileStatus};

    let diffs = vec![Diff {
        base: "main".to_string(),
        target: "feat/hooks".to_string(),
        base_commit_id: "aaa".to_string(),
        target_commit_id: "bbb".to_string(),
        files: vec![
            FileChange {
                path: "hooks/a.py".to_string(),
                status: FileStatus::Modified,
                additions: 10,
                deletions: 2,
            },
            FileChange {
                path: "hooks/a-selftest.py".to_string(),
                status: FileStatus::Modified,
                additions: 12,
                deletions: 1,
            },
            FileChange {
                path: "hooks/b.py".to_string(),
                status: FileStatus::Modified,
                additions: 8,
                deletions: 1,
            },
            FileChange {
                path: "hooks/b-selftest.py".to_string(),
                status: FileStatus::Modified,
                additions: 9,
                deletions: 0,
            },
            FileChange {
                path: "hooks/c.py".to_string(),
                status: FileStatus::Added,
                additions: 20,
                deletions: 0,
            },
            FileChange {
                path: "hooks/c_selftest.py".to_string(),
                status: FileStatus::Added,
                additions: 15,
                deletions: 0,
            },
            FileChange {
                path: "scripts/installer.sh".to_string(),
                status: FileStatus::Modified,
                additions: 14,
                deletions: 3,
            },
            FileChange {
                path: "scripts/installer-selftest.sh".to_string(),
                status: FileStatus::Modified,
                additions: 18,
                deletions: 2,
            },
        ],
        stats: DiffStats {
            files_changed: 8,
            additions: 106,
            deletions: 9,
            copied: 0,
        },
        commits: vec![],
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_changed_tests(&diffs, tmp.path()).expect("changed tests");
    let changed_tests =
        std::fs::read_to_string(tmp.path().join("changed-tests.txt")).expect("read");
    assert!(changed_tests.contains("# Changed test files: 4"));
    assert!(changed_tests.contains("hooks/a-selftest.py"));
    assert!(changed_tests.contains("hooks/b-selftest.py"));
    assert!(changed_tests.contains("hooks/c_selftest.py"));
    assert!(changed_tests.contains("scripts/installer-selftest.sh"));
    assert!(!changed_tests.contains("scripts/installer.sh\n"));

    let signal = signal::compute_coverage_signal(&diffs, None, None);
    assert_eq!(signal.total_source_files, 4);
    assert_eq!(signal.covered_count, 4);
    assert_eq!(signal.non_code_count, 0);
    assert_eq!(signal.coverage_pct, Some(100));

    let delta = signal::CoverageDelta::from_signal(&signal);
    let config = create_test_config(PolicyConfig::default());
    generate_pr_review(tmp.path(), &config, &diffs, &[], &[], &delta, None).expect("pr review");
    let pr_review = std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read");
    assert!(pr_review.contains("**Code (excluding tests):** 4"));
    assert!(pr_review.contains("**Tests:** 4"));
    assert!(pr_review.contains("**Non-code:** 0"));
}

#[test]
fn pr_review_counts_code_test_and_non_code_separately() {
    use crate::git::{DiffStats, FileChange, FileStatus};
    use crate::heuristics::{DeadParrot, HeuristicsResult, LoctreeAnalysis, TwinsAnalysis};

    let commit_subject = "fix: preserve the complete and unusually long commit subject explaining the parser behavior | including the final words";
    let diffs = vec![Diff {
        base: "main".to_string(),
        target: "feature".to_string(),
        base_commit_id: "aaa".to_string(),
        target_commit_id: "bbb".to_string(),
        files: vec![
            FileChange {
                path: "src/lib.rs".to_string(),
                status: FileStatus::Modified,
                additions: 10,
                deletions: 5,
            },
            FileChange {
                path: "tests/integration.rs".to_string(),
                status: FileStatus::Added,
                additions: 80,
                deletions: 0,
            },
            FileChange {
                path: "README.md".to_string(),
                status: FileStatus::Modified,
                additions: 6,
                deletions: 1,
            },
            FileChange {
                path: "Makefile".to_string(),
                status: FileStatus::Added,
                additions: 8,
                deletions: 0,
            },
        ],
        stats: DiffStats {
            files_changed: 4,
            additions: 104,
            deletions: 6,
            copied: 0,
        },
        commits: vec![crate::git::CommitInfo {
            id: "abcdef".to_string(),
            short_id: "abcdef".to_string(),
            author: "Author".to_string(),
            email: "author@example.test".to_string(),
            date: "2026-09-09".to_string(),
            message: commit_subject.to_string(),
        }],
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    let mut config = create_test_config(PolicyConfig::default());
    config.run_heuristics = true;
    let heuristics = HeuristicsResult {
        summary: crate::heuristics::HeuristicsSummary {
            total_files: 1,
            ..Default::default()
        },
        loctree: Some(LoctreeAnalysis {
            twins: TwinsAnalysis {
                exact_twins: serde_json::from_value(serde_json::json!([{
                    "file_a": "untouched/one.py",
                    "file_b": "untouched/two.py",
                    "symbol": "helper"
                }]))
                .expect("twin fixture"),
                dead_parrots: vec![DeadParrot {
                    file: "src/lib.rs".to_string(),
                    symbol: "unused_helper".to_string(),
                    kind: "function".to_string(),
                    line: 7,
                }],
                ..Default::default()
            },
            available: true,
            ..Default::default()
        }),
        ..Default::default()
    };

    generate_pr_review(
        tmp.path(),
        &config,
        &diffs,
        &[],
        &[],
        &CoverageDelta {
            total_source: 1,
            covered_count: 1,
            pct: Some(100),
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        Some(&heuristics),
    )
    .expect("pr review");
    let content = std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read");

    assert!(content.contains(&commit_subject.replace('|', "\\|")));
    assert!(!content.contains("low-risk"));
    assert!(!content.contains("dedup wins"));
    assert!(content.contains("| Code files (excluding tests) | 1 |"));
    assert!(content.contains("**Code (excluding tests):** 1"));
    assert!(content.contains("**Tests:** 1"));
    assert!(content.contains("**Non-code:** 2"));
    assert!(content.contains("| Non-code files | 2 |"));
    assert!(content.contains("## Structural Signals"));
    assert!(
        content
            .contains("Hotspots: 1 file(s) crossed the hotspot threshold (`>=80` changed lines).")
    );
    assert!(content.contains("Top hotspots: `tests/integration.rs` (80)"));
    assert!(content.contains("Loctree twins: 1 exact twin pair(s) and 1 unused symbol(s)."));
}

#[test]
fn pr_review_top_hotspots_follow_churn_ranking_in_markdown_and_json() {
    use crate::git::{DiffStats, FileChange, FileStatus};
    use crate::regression::RegressionContext;

    let diffs = vec![
        Diff {
            base: "main".to_string(),
            target: "feature".to_string(),
            base_commit_id: "aaa".to_string(),
            target_commit_id: "bbb".to_string(),
            files: vec![
                FileChange {
                    path: "src/aa.rs".to_string(),
                    status: FileStatus::Modified,
                    additions: 81,
                    deletions: 0,
                },
                FileChange {
                    path: "src/logging.rs".to_string(),
                    status: FileStatus::Modified,
                    additions: 96,
                    deletions: 0,
                },
                FileChange {
                    path: "src/note.rs".to_string(),
                    status: FileStatus::Modified,
                    additions: 85,
                    deletions: 0,
                },
            ],
            stats: DiffStats {
                files_changed: 3,
                additions: 262,
                deletions: 0,
                copied: 0,
            },
            commits: vec![],
        },
        Diff {
            base: "release".to_string(),
            target: "feature".to_string(),
            base_commit_id: "ccc".to_string(),
            target_commit_id: "bbb".to_string(),
            files: vec![FileChange {
                path: "src/storage.rs".to_string(),
                status: FileStatus::Modified,
                additions: 106,
                deletions: 0,
            }],
            stats: DiffStats {
                files_changed: 1,
                additions: 106,
                deletions: 0,
                copied: 0,
            },
            commits: vec![],
        },
    ];
    let expected_markdown =
        "Top hotspots: `src/storage.rs` (106), `src/logging.rs` (96), `src/note.rs` (85)";

    let tmp = tempfile::tempdir().expect("tempdir");
    let config = create_test_config(PolicyConfig::default());
    generate_pr_review(
        tmp.path(),
        &config,
        &diffs,
        &[],
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        None,
    )
    .expect("pr review");
    let regression = crate::regression::diff::analyze(&RegressionContext {
        files_changed: 4,
        insertions: 368,
        file_stats: diffs
            .iter()
            .flat_map(|diff| &diff.files)
            .map(|file| (file.path.clone(), 'M', file.additions, file.deletions))
            .collect(),
        ..Default::default()
    });
    super::review_html::generate_review_summary_with_data(
        tmp.path(),
        &[],
        "PR: not queried",
        0,
        &regression,
    )
    .expect("review summary");
    let review = fs::read_to_string(tmp.path().join("PR_REVIEW.md")).unwrap();
    assert!(review.contains(expected_markdown));
    assert!(!review.contains("`src/aa.rs` (81)"));
    let summary = fs::read_to_string(tmp.path().join("REVIEW_SUMMARY.md")).unwrap();
    assert!(summary.contains("- `src/storage.rs` (106 changed lines)\n- `src/logging.rs` (96 changed lines)\n- `src/note.rs` (85 changed lines)"));
    assert!(!summary.contains("src/aa.rs"));
    let json = serde_json::to_value(regression).expect("serialize diff regression");
    let json_hotspots = json["top_hotspots"].as_array().expect("top hotspots");
    assert_eq!(
        json_hotspots
            .iter()
            .map(|entry| entry["file"].as_str().expect("file"))
            .collect::<Vec<_>>(),
        [
            "src/storage.rs",
            "src/logging.rs",
            "src/note.rs",
            "src/aa.rs",
        ]
    );
}

#[test]
fn pr_review_uses_coverage_delta_for_warning_summary() {
    let diffs = vec![Diff {
        target: "feature".to_string(),
        base: "main".to_string(),
        target_commit_id: "abc123".to_string(),
        base_commit_id: "def456".to_string(),
        files: vec![FileChange {
            path: "src/lib.rs".to_string(),
            status: FileStatus::Modified,
            additions: 10,
            deletions: 2,
        }],
        stats: DiffStats {
            files_changed: 1,
            additions: 10,
            deletions: 2,
            copied: 0,
        },
        commits: vec![],
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    let config = create_test_config(PolicyConfig::default());

    generate_pr_review(
        tmp.path(),
        &config,
        &diffs,
        &[],
        &[],
        &CoverageDelta {
            total_source: 4,
            covered_count: 1,
            pct: Some(25),
            uncovered: vec![crate::artifacts::signal::CoverageFile {
                status: 'M',
                path: "src/lib.rs".to_string(),
            }],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        None,
    )
    .expect("pr review");
    let content = std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read");

    assert!(content.contains(
        "Test-change matching: 25% (1/4 changed code files; heuristic, not execution coverage)"
    ));
    assert!(
            content.contains(
                "Rust caveat: coverage heuristic may miss inline `#[cfg(test)]` modules inside changed `.rs` files."
            )
        );
}

#[test]
fn pr_review_surfaces_quick_wins_for_rust_signal_gaps_and_cargo_audit() {
    let diffs = vec![Diff {
        target: "feature".to_string(),
        base: "main".to_string(),
        target_commit_id: "abc123".to_string(),
        base_commit_id: "def456".to_string(),
        files: vec![FileChange {
            path: "Cargo.lock".to_string(),
            status: FileStatus::Modified,
            additions: 5,
            deletions: 2,
        }],
        stats: DiffStats {
            files_changed: 1,
            additions: 5,
            deletions: 2,
            copied: 0,
        },
        commits: vec![],
    }];
    let checks = vec![CheckResult {
        name: "Cargo audit".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(1),
        output: sample_cargo_audit_output(),
        cached: false,
        provenance: None,
    }];

    let tmp = tempfile::tempdir().expect("tempdir");
    let mut config = create_test_config(PolicyConfig::default());
    config.run_tests = false;
    config.run_lint = false;
    let skipped = [
        crate::checks::SkippedCheck {
            id: "cargo_test".to_string(),
            name: "Cargo Test".to_string(),
            reason: "tests disabled".to_string(),
        },
        crate::checks::SkippedCheck {
            id: "clippy".to_string(),
            name: "Clippy".to_string(),
            reason: "lint disabled".to_string(),
        },
    ];
    generate_pr_review(
        tmp.path(),
        &config,
        &diffs,
        &checks,
        &skipped,
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        None,
    )
    .expect("pr review");
    let content = std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read");

    assert!(content.contains("## Quick Wins"));
    assert!(content.contains("Enable `cargo test` for this run"));
    assert!(content.contains("Enable `cargo clippy` for this run"));
    assert!(content.contains("Bump `example-crate` to `>=0.3.2`"));
    assert!(content.contains(
        "Not executed by this PrView run. Reason: tests disabled. External CI status not included."
    ));
}

#[test]
fn plan_context_artifacts_marks_tauri_info_deferred_for_fast_remote_only() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut config = create_test_config(PolicyConfig::default());
    config.repo_root = tmp.path().to_path_buf();
    config.remote_only = true;
    config.profile.has_cargo = true;
    config.profile.cargo_root = Some(tmp.path().join("src-tauri"));
    std::fs::create_dir_all(tmp.path().join("src-tauri/capabilities")).expect("create tauri dir");
    // Create src-tauri/Cargo.toml so is_tauri_project() detects this as a Tauri project.
    std::fs::write(
        tmp.path().join("src-tauri/Cargo.toml"),
        "[package]\nname = \"app\"\n",
    )
    .expect("create tauri Cargo.toml");

    let diffs = vec![Diff {
        base: "main".to_string(),
        target: "feature/desktop".to_string(),
        base_commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        target_commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        files: vec![FileChange {
            path: "src-tauri/tauri.conf.json".to_string(),
            status: FileStatus::Modified,
            additions: 2,
            deletions: 1,
        }],
        stats: DiffStats {
            files_changed: 1,
            additions: 2,
            deletions: 1,
            copied: 0,
        },
        commits: vec![],
    }];

    // No shared snapshot in this fixture, so the reviewed tree is the repo root.
    let decisions = plan_context_artifacts(
        &config,
        &config.repo_root.clone(),
        &diffs,
        &[],
        &crate::ledger::TaskLedger::new(),
    );
    let tauri_info = decisions
        .iter()
        .find(|decision| decision.key == "tauri_info")
        .expect("tauri info decision");

    assert!(!tauri_info.generated);
    assert!(tauri_info.recommended);
    assert!(
        tauri_info
            .reason
            .contains("Tauri config/build files changed")
    );
}

#[test]
fn tauri_context_dir_preserves_local_path_and_rebases_the_snapshot() {
    let repo = tempfile::tempdir().expect("repo");
    let snapshot = tempfile::tempdir().expect("snapshot");
    let local_tauri = repo.path().join("desktop/src-tauri");
    let mut config = create_test_config(PolicyConfig::default());
    config.repo_root = repo.path().to_path_buf();
    config.profile.cargo_root = Some(local_tauri.clone());

    assert_eq!(
        tauri_dir_in_context_tree(&config, repo.path()),
        local_tauri,
        "local reviews keep the previously selected cargo root",
    );
    assert_eq!(
        tauri_dir_in_context_tree(&config, snapshot.path()),
        snapshot.path().join("desktop/src-tauri"),
        "off-HEAD reviews project that relative layout onto the reviewed tree",
    );
}

#[test]
fn static_tauri_commands_follow_the_shared_reviewed_tree() {
    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let repo = tempfile::tempdir().expect("repo");
    run_git_fixture(repo.path(), &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(repo.path().join("src-tauri/src")).expect("base tauri layout");
    write_commit_fixture(
        repo.path(),
        "src-tauri/Cargo.toml",
        "[package]\nname = \"desktop\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write_commit_fixture(repo.path(), "src-tauri/src/lib.rs", "mod local;\n");
    let base_sha = write_commit_fixture(
        repo.path(),
        "src-tauri/src/local.rs",
        "#[tauri::command]\npub fn base_command() {}\n",
    );

    run_git_fixture(repo.path(), &["checkout", "-q", "-b", "feature"]);
    std::fs::remove_file(repo.path().join("src-tauri/src/local.rs")).expect("remove base command");
    std::fs::create_dir_all(repo.path().join("src-tauri/src/commands"))
        .expect("target command layout");
    std::fs::write(
        repo.path().join("src-tauri/src/lib.rs"),
        "#[path = \"commands/target.rs\"]\nmod target;\n",
    )
    .expect("target crate root");
    std::fs::write(
        repo.path().join("src-tauri/src/commands/target.rs"),
        "#[tauri::command]\npub fn target_command() {}\n",
    )
    .expect("target command");
    run_git_fixture(repo.path(), &["add", "-A"]);
    run_git_fixture(
        repo.path(),
        &[
            "-c",
            "user.name=prview test",
            "-c",
            "user.email=prview@example.test",
            "commit",
            "-q",
            "-m",
            "target tauri layout",
        ],
    );
    let target_sha = String::from_utf8(
        git_cmd()
            .args(["rev-parse", "HEAD"])
            .current_dir(repo.path())
            .output()
            .expect("target rev-parse")
            .stdout,
    )
    .expect("UTF-8 target sha")
    .trim()
    .to_owned();

    run_git_fixture(repo.path(), &["checkout", "-q", "main"]);
    std::fs::remove_dir_all(repo.path().join("src-tauri")).expect("remove local tauri layout");
    std::fs::create_dir_all(repo.path().join("local-shell/src")).expect("different local layout");
    std::fs::write(
        repo.path().join("local-shell/src/local.rs"),
        "#[tauri::command]\npub fn local_only_command() {}\n",
    )
    .expect("local-only command");

    let snapshot = crate::git::create_worktree_snapshot(repo.path(), &target_sha)
        .expect("shared reviewed snapshot");
    let ledger = crate::ledger::TaskLedger::new();
    ledger.set_shared_snapshot(Some(snapshot));
    let diffs = [Diff {
        base: "main".to_string(),
        target: "feature".to_string(),
        base_commit_id: base_sha.clone(),
        target_commit_id: target_sha.clone(),
        files: vec![
            FileChange {
                path: "src-tauri/src/local.rs".to_string(),
                status: FileStatus::Deleted,
                additions: 0,
                deletions: 2,
            },
            FileChange {
                path: "src-tauri/src/commands/target.rs".to_string(),
                status: FileStatus::Added,
                additions: 2,
                deletions: 0,
            },
            FileChange {
                path: "src-tauri/src/lib.rs".to_string(),
                status: FileStatus::Modified,
                additions: 2,
                deletions: 1,
            },
        ],
        stats: DiffStats {
            files_changed: 3,
            additions: 4,
            deletions: 3,
            copied: 0,
        },
        commits: vec![],
    }];
    let output = tempfile::tempdir().expect("output");
    let pack = output.path().join("pack");

    generate_fixture_pack_with_ledger_and_diffs(
        repo.path(),
        &pack,
        &target_sha,
        &base_sha,
        &crate::governor::ResourceGovernor::new(),
        &ledger,
        FixturePackOptions {
            diffs: &diffs,
            ..Default::default()
        },
    )
    .expect("reviewed-tree pack");

    let commands = std::fs::read_to_string(pack.join("30_context/tauri-commands.txt"))
        .expect("reviewed Tauri commands artifact");
    assert!(
        commands.contains("[ADDED] src/commands/target.rs:target_command"),
        "target snapshot command missing: {commands}",
    );
    assert!(
        commands.contains("[REMOVED] src/local.rs:base_command"),
        "base command delta missing: {commands}",
    );
    assert!(
        !commands.contains("local_only_command") && !commands.contains("local-shell"),
        "local checkout layout leaked into reviewed Tauri truth: {commands}",
    );
}

/// PRV-CONTEXT-SNAPSHOT-PROVENANCE, the call site. `generate_ghost_refs` takes
/// the tree to audit as an argument and its own unit tests prove it honours
/// whatever it is handed — which is exactly why they cannot see this defect:
/// reverting the caller in `generate()` to the ambient `repo.path()` reproduces
/// the original incident with the whole suite still green. This test guards the
/// seam instead of the function, through the real `generate()` call site.
///
/// The fixture makes the two trees disagree about the audit: the reviewed
/// snapshot carries the tracked ghost (`src/consumer.rs` still imports the
/// deleted module), while the operator's off-`HEAD` checkout additionally holds
/// an untracked scratch file that belongs to no PR. A pack anchored on the
/// reviewed tree names the first and cannot see the second.
#[test]
fn ghost_audit_in_the_pack_follows_the_shared_reviewed_tree() {
    let publication_home = tempfile::tempdir().expect("publication home");
    let _publication_home =
        crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let repo = tempfile::tempdir().expect("repo");
    run_git_fixture(repo.path(), &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(repo.path().join("src")).expect("src dir");
    write_commit_fixture(repo.path(), "src/legacy_widget.rs", "pub fn render() {}\n");
    let base_sha = write_commit_fixture(
        repo.path(),
        "src/consumer.rs",
        "use crate::legacy_widget::render;\npub fn call() {\n    render();\n}\n",
    );

    run_git_fixture(repo.path(), &["checkout", "-q", "-b", "feature"]);
    std::fs::remove_file(repo.path().join("src/legacy_widget.rs")).expect("delete the module");
    run_git_fixture(repo.path(), &["add", "-A"]);
    run_git_fixture(
        repo.path(),
        &[
            "-c",
            "user.name=prview test",
            "-c",
            "user.email=prview@example.test",
            "commit",
            "-q",
            "-m",
            "drop the legacy widget",
        ],
    );
    let target_sha = String::from_utf8(
        git_cmd()
            .args(["rev-parse", "HEAD"])
            .current_dir(repo.path())
            .output()
            .expect("target rev-parse")
            .stdout,
    )
    .expect("UTF-8 target sha")
    .trim()
    .to_owned();

    // The operator never checks the target out: they stay on `main` and keep an
    // untracked scratch file of their own. Both facts are invisible to the PR.
    run_git_fixture(repo.path(), &["checkout", "-q", "main"]);
    std::fs::write(
        repo.path().join("src/scratch_local.rs"),
        "use crate::legacy_widget::render;\n",
    )
    .expect("untracked local scratch");

    let snapshot = crate::git::create_worktree_snapshot(repo.path(), &target_sha)
        .expect("shared reviewed snapshot");
    let ledger = crate::ledger::TaskLedger::new();
    ledger.set_shared_snapshot(Some(snapshot));
    let diffs = [Diff {
        base: "main".to_string(),
        target: "feature".to_string(),
        base_commit_id: base_sha.clone(),
        target_commit_id: target_sha.clone(),
        files: vec![FileChange {
            path: "src/legacy_widget.rs".to_string(),
            status: FileStatus::Deleted,
            additions: 0,
            deletions: 1,
        }],
        stats: DiffStats {
            files_changed: 1,
            additions: 0,
            deletions: 1,
            copied: 0,
        },
        commits: vec![],
    }];
    let output = tempfile::tempdir().expect("output");
    let pack = output.path().join("pack");
    // Spelled without an exhaustive literal, like every other fixture here, so
    // a new `FixturePackOptions` field does not break this call site.
    let options = FixturePackOptions {
        diffs: &diffs,
        ..Default::default()
    };

    generate_fixture_pack_with_ledger_and_diffs(
        repo.path(),
        &pack,
        &target_sha,
        &base_sha,
        &crate::governor::ResourceGovernor::new(),
        &ledger,
        FixturePackOptions {
            worktree_head: FixtureWorktreeHead::Sha(&base_sha),
            ..options
        },
    )
    .expect("reviewed-tree pack");

    let audit = std::fs::read_to_string(pack.join("30_context/GHOST_REFERENCES.json"))
        .expect("the reviewed tree still references the deleted module, so the audit must exist");
    assert!(
        audit.contains("src/consumer.rs"),
        "the reviewed tree's own dangling reference is missing from the audit: {audit}",
    );
    assert!(
        !audit.contains("scratch_local"),
        "the operator's untracked file leaked into the reviewed pack's ghost audit: {audit}",
    );
    let report = std::fs::read_to_string(pack.join("30_context/GHOST_REFERENCES.md"))
        .expect("ghost audit narrative");
    assert!(
        !report.contains("scratch_local"),
        "the operator's untracked file leaked into the ghost narrative: {report}",
    );
}

// ---- PRV-203: Ownership Map ----

#[test]
fn test_parse_codeowners() {
    let content = r#"
# This is a comment
*.rs @rust-team
src/checks/ @quality-team @rust-team
docs/* @docs-team

# Empty line above
Cargo.toml @infra
"#;
    let entries = parse_codeowners(content);
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0].pattern, "*.rs");
    assert_eq!(entries[0].owners, vec!["@rust-team"]);
    assert_eq!(entries[1].pattern, "src/checks/");
    assert_eq!(entries[1].owners, vec!["@quality-team", "@rust-team"]);
    assert_eq!(entries[2].pattern, "docs/*");
    assert_eq!(entries[2].owners, vec!["@docs-team"]);
    assert_eq!(entries[3].pattern, "Cargo.toml");
    assert_eq!(entries[3].owners, vec!["@infra"]);
}

#[test]
fn test_find_owner_codeowners_match() {
    let entries = vec![
        OwnershipEntry {
            pattern: "*.rs".into(),
            owners: vec!["@rust-team".into()],
        },
        OwnershipEntry {
            pattern: "src/checks/".into(),
            owners: vec!["@quality-team".into()],
        },
    ];
    // src/checks/foo.rs matches both *.rs and src/checks/ — last match wins
    assert_eq!(find_owner("src/checks/foo.rs", &entries), "@quality-team");
    // src/main.rs matches *.rs only
    assert_eq!(find_owner("src/main.rs", &entries), "@rust-team");
}

#[test]
fn test_find_owner_fallback_module() {
    let entries: Vec<OwnershipEntry> = vec![];
    assert_eq!(find_owner("src/checks/foo.rs", &entries), "checks");
    assert_eq!(find_owner("tests/unit.rs", &entries), "tests");
    assert_eq!(find_owner("src/main.rs", &entries), "src");
}

#[test]
fn test_find_owner_unassigned_root() {
    let entries: Vec<OwnershipEntry> = vec![];
    assert_eq!(find_owner("Cargo.toml", &entries), "root");
}

#[test]
fn test_codeowners_pattern_extension_glob() {
    assert!(codeowners_pattern_matches("*.rs", "src/main.rs"));
    assert!(codeowners_pattern_matches("*.rs", "deep/nested/file.rs"));
    assert!(!codeowners_pattern_matches("*.rs", "src/main.ts"));
}

#[test]
fn test_codeowners_pattern_directory_slash() {
    assert!(codeowners_pattern_matches(
        "src/checks/",
        "src/checks/foo.rs"
    ));
    assert!(codeowners_pattern_matches(
        "src/checks/",
        "src/checks/sub/bar.rs"
    ));
    assert!(!codeowners_pattern_matches(
        "src/checks/",
        "src/checksum.rs"
    ));
}

#[test]
fn test_codeowners_pattern_directory_star() {
    assert!(codeowners_pattern_matches("docs/*", "docs/README.md"));
    assert!(!codeowners_pattern_matches("docs/*", "docs/api/index.html"));
    assert!(!codeowners_pattern_matches(
        "docs/*",
        "documentation/file.md"
    ));
}

#[test]
fn test_codeowners_pattern_exact_match() {
    assert!(codeowners_pattern_matches("Cargo.toml", "Cargo.toml"));
    assert!(codeowners_pattern_matches("Cargo.toml", "src/Cargo.toml"));
    assert!(!codeowners_pattern_matches("/Cargo.toml", "src/Cargo.toml"));
}

#[test]
fn test_codeowners_pattern_prefix_match() {
    assert!(codeowners_pattern_matches("src", "src/main.rs"));
    assert!(!codeowners_pattern_matches("src", "srclib/foo.rs"));
}

#[test]
fn test_codeowners_pattern_double_star_extension() {
    assert!(codeowners_pattern_matches("**/*.rs", "src/main.rs"));
    assert!(codeowners_pattern_matches(
        "**/*.rs",
        "deep/nested/dir/file.rs"
    ));
    assert!(codeowners_pattern_matches("**/*.rs", "file.rs"));
    assert!(!codeowners_pattern_matches("**/*.rs", "src/main.ts"));
    assert!(!codeowners_pattern_matches("**/*.rs", "src/rs/file.txt"));
}

#[test]
fn test_codeowners_pattern_double_star_dirname() {
    assert!(codeowners_pattern_matches("**/vendor/", "vendor/lib.rs"));
    assert!(codeowners_pattern_matches(
        "**/vendor/",
        "src/vendor/lib.rs"
    ));
    assert!(codeowners_pattern_matches(
        "**/vendor/",
        "deep/nested/vendor/file.txt"
    ));
    assert!(!codeowners_pattern_matches(
        "**/vendor/",
        "vendorlib/foo.rs"
    ));
    assert!(!codeowners_pattern_matches(
        "**/vendor/",
        "src/vendorlib/foo.rs"
    ));
}

#[test]
fn test_codeowners_pattern_double_star_filename() {
    assert!(codeowners_pattern_matches("**/Makefile", "Makefile"));
    assert!(codeowners_pattern_matches("**/Makefile", "src/Makefile"));
    assert!(codeowners_pattern_matches(
        "**/Makefile",
        "deep/nested/Makefile"
    ));
    assert!(!codeowners_pattern_matches("**/Makefile", "Makefile.bak"));
}

#[test]
fn test_codeowners_last_match_wins() {
    let entries = vec![
        OwnershipEntry {
            pattern: "*.rs".into(),
            owners: vec!["@general".into()],
        },
        OwnershipEntry {
            pattern: "src/".into(),
            owners: vec!["@src-team".into()],
        },
        OwnershipEntry {
            pattern: "src/checks/".into(),
            owners: vec!["@quality-team".into()],
        },
    ];
    // All three patterns match, but last wins
    assert_eq!(find_owner("src/checks/foo.rs", &entries), "@quality-team");
    // First two match, second wins
    assert_eq!(find_owner("src/main.rs", &entries), "@src-team");
}

// ---- PRV-204: Flaky Score computation ----

/// Helper: create a temporary directory structure with report.json files
/// and return the path to a "current run" directory inside it.
fn setup_flaky_test_dir(runs: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let branch_dir = tmp.path().join("branch");
    fs::create_dir_all(&branch_dir).unwrap();

    for (dir_name, report_content) in runs {
        let run_dir = branch_dir.join(dir_name);
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(run_dir.join("report.json"), report_content).unwrap();
    }

    // Current run dir (newest timestamp)
    let current = branch_dir.join("20260302-180000");
    fs::create_dir_all(&current).unwrap();

    (tmp, current)
}

fn report_json_with_checks(checks: &[(&str, &str, &str)]) -> String {
    let checks_json: Vec<String> = checks.iter().map(|(id, name, status)| {
            format!(r#"{{"id":"{}","name":"{}","status":"{}","blocking":false,"cached":false,"duration_ms":1000}}"#, id, name, status)
        }).collect();
    format!(
        r#"{{"schema_version":"1","gate":{{"quality_pass":true,"allow_merge":true}},"checks":[{}],"diff":{{"files_changed":1}},"quality":{{}}}}"#,
        checks_json.join(",")
    )
}

#[test]
fn test_flaky_scores_empty_with_single_run() {
    let report = report_json_with_checks(&[("cargo", "cargo check", "PASS")]);
    let (_tmp, current) = setup_flaky_test_dir(&[("20260302-100000", &report)]);
    let scores = compute_flaky_scores(&current, 20);
    assert!(
        scores.is_empty(),
        "Single run should produce no flaky scores"
    );
}

#[test]
fn test_flaky_scores_stable_checks() {
    let report1 = report_json_with_checks(&[
        ("cargo", "cargo check", "PASS"),
        ("clippy", "clippy", "PASS"),
    ]);
    let report2 = report_json_with_checks(&[
        ("cargo", "cargo check", "PASS"),
        ("clippy", "clippy", "PASS"),
    ]);
    let (_tmp, current) =
        setup_flaky_test_dir(&[("20260301-100000", &report1), ("20260302-100000", &report2)]);
    let scores = compute_flaky_scores(&current, 20);
    assert!(
        scores.is_empty(),
        "Stable checks should produce no flaky scores"
    );
}

#[test]
fn test_flaky_scores_one_flaky_check() {
    let report1 = report_json_with_checks(&[
        ("cargo", "cargo check", "PASS"),
        ("cargo_test", "cargo test", "PASS"),
    ]);
    let report2 = report_json_with_checks(&[
        ("cargo", "cargo check", "PASS"),
        ("cargo_test", "cargo test", "FAIL"),
    ]);
    let report3 = report_json_with_checks(&[
        ("cargo", "cargo check", "PASS"),
        ("cargo_test", "cargo test", "PASS"),
    ]);
    let (_tmp, current) = setup_flaky_test_dir(&[
        ("20260301-100000", &report1),
        ("20260301-120000", &report2),
        ("20260302-100000", &report3),
    ]);
    let scores = compute_flaky_scores(&current, 20);
    assert_eq!(scores.len(), 1, "Should detect one flaky check");
    assert_eq!(scores[0].check_id, "cargo_test");
    assert_eq!(scores[0].transitions, 2);
    assert!(
        (scores[0].flaky_score - 1.0).abs() < f64::EPSILON,
        "Flaky score should be 1.0"
    );
    assert_eq!(scores[0].confidence, "low");
}

#[test]
fn test_flaky_scores_confidence_levels() {
    // Build 8 runs where cargo_test flips once at the boundary
    let mut runs: Vec<(String, String)> = Vec::new();
    for i in 0..8 {
        let status = if i < 4 { "PASS" } else { "FAIL" };
        let ts = format!("2026030{}-{:02}0000", i / 3 + 1, i % 10);
        let report = report_json_with_checks(&[("cargo_test", "cargo test", status)]);
        runs.push((ts, report));
    }
    let runs_ref: Vec<(&str, &str)> = runs.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let (_tmp, current) = setup_flaky_test_dir(&runs_ref);
    let scores = compute_flaky_scores(&current, 20);
    assert_eq!(scores.len(), 1);
    assert_eq!(
        scores[0].confidence, "high",
        "8 runs should be high confidence"
    );
}

#[test]
fn test_flaky_scores_skips_malformed_reports() {
    let good_report = report_json_with_checks(&[("cargo", "cargo check", "PASS")]);
    let (_tmp, current) = setup_flaky_test_dir(&[
        ("20260301-100000", &good_report),
        ("20260301-120000", "not valid json at all"),
        ("20260302-100000", &good_report),
    ]);
    // Should not panic; malformed report is silently skipped
    let scores = compute_flaky_scores(&current, 20);
    // Two valid runs with same status => stable
    assert!(
        scores.is_empty(),
        "Malformed reports should be skipped gracefully"
    );
}

#[test]
fn test_flaky_scores_sorted_by_score_descending() {
    // Check A: flips every run (score = 1.0)
    // Check B: flips once in 3 runs (score = 0.5)
    let r1 = report_json_with_checks(&[("a", "Check A", "PASS"), ("b", "Check B", "PASS")]);
    let r2 = report_json_with_checks(&[("a", "Check A", "FAIL"), ("b", "Check B", "FAIL")]);
    let r3 = report_json_with_checks(&[("a", "Check A", "PASS"), ("b", "Check B", "FAIL")]);
    let (_tmp, current) = setup_flaky_test_dir(&[
        ("20260301-100000", &r1),
        ("20260301-120000", &r2),
        ("20260302-100000", &r3),
    ]);
    let scores = compute_flaky_scores(&current, 20);
    assert_eq!(scores.len(), 2);
    assert_eq!(
        scores[0].check_id, "a",
        "Highest flaky score should be first"
    );
    assert!(
        scores[0].flaky_score > scores[1].flaky_score,
        "Should be sorted descending"
    );
}

#[test]
fn test_build_regression_patch_text_is_none_when_empty() {
    assert_eq!(build_regression_patch_text(&[]), None);
}

#[test]
fn test_build_regression_patch_text_truncates_on_char_boundary_and_appends_note() {
    let prefix = "a".repeat(MAX_PATCH_TEXT_BYTES - 1);
    let patch_text = format!("{prefix}ż");

    let built = build_regression_patch_text(&[patch_text]).expect("patch text");

    assert!(built.starts_with(&prefix));
    assert!(!built.contains('ż'));
    assert!(built.contains("Patch text truncated (>2 MB)"));
    assert!(built.is_char_boundary(prefix.len()));
}

// -----------------------------------------------------------------------
// PRV-205: Lint findings projection tests
// -----------------------------------------------------------------------

#[test]
fn test_is_lint_check_identification() {
    assert!(is_lint_check("cargo clippy"));
    assert!(is_lint_check("ESLint"));
    assert!(is_lint_check("ruff"));
    assert!(is_lint_check("mypy"));
    assert!(is_lint_check("pylint check"));
    assert!(is_lint_check("biome lint"));
    assert!(is_lint_check("stylelint"));
    assert!(!is_lint_check("cargo check"));
    assert!(!is_lint_check("cargo test"));
    assert!(!is_lint_check("cargo audit"));
    assert!(!is_lint_check("vitest"));
}

fn lint_finding(check_id: &str, file: &str, in_diff: Option<bool>) -> DashboardFinding {
    DashboardFinding {
        level: "warning",
        check_name: "Clippy".into(),
        check_id: check_id.into(),
        message: "unused variable".into(),
        in_diff,
        file: Some(file.into()),
        line: Some(1),
    }
}

fn lint_check(name: &str, status: CheckStatus) -> CheckResult {
    CheckResult {
        name: name.into(),
        status,
        duration: Duration::from_secs(1),
        output: String::new(),
        cached: false,
        provenance: None,
    }
}

#[test]
fn lint_projection_regroups_canonical_in_diff_states() {
    let checks = vec![lint_check("cargo clippy", CheckStatus::Warnings)];
    let findings = vec![
        lint_finding("cargo_clippy", "src/main.rs", Some(true)),
        lint_finding("cargo_clippy", "src/lib.rs", Some(true)),
        lint_finding("cargo_clippy", "src/legacy.rs", Some(false)),
        lint_finding("cargo_clippy", "src/unknown.rs", None),
    ];

    let metrics = project_lint_metrics(&checks, &findings);

    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].check_name, "cargo clippy");
    assert_eq!(metrics[0].findings_in_changed_files, 2);
    assert_eq!(metrics[0].findings_outside_changed_files, 1);
    assert_eq!(metrics[0].findings_origin_unknown, 1);
    assert_eq!(metrics[0].total_findings, 4);
    assert_eq!(
        metrics[0].changed_files_with_findings,
        vec!["src/lib.rs".to_string(), "src/main.rs".to_string()],
        "only findings the canonical model located in changed files are listed"
    );
}

#[test]
fn lint_projection_never_reparses_check_output() {
    // The check output is full of file:line noise; without canonical findings
    // the projection must report nothing rather than inventing counts.
    let mut check = lint_check("cargo clippy", CheckStatus::Warnings);
    check.output =
        "warning: unused\n  --> src/main.rs:10:5\nwarning: unused\n  --> src/lib.rs:20:1\n".into();

    let metrics = project_lint_metrics(&[check], &[]);

    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].total_findings, 0);
    assert_eq!(metrics[0].findings_in_changed_files, 0);
}

#[test]
fn lint_projection_keeps_the_canonical_status_of_checks_that_did_not_run() {
    let checks = vec![
        lint_check("cargo clippy", CheckStatus::Skipped),
        lint_check("eslint", CheckStatus::Error),
    ];

    let metrics = project_lint_metrics(&checks, &[]);

    assert_eq!(
        metrics.len(),
        2,
        "a check that did not run is still reported"
    );
    assert_eq!(metrics[0].status, CheckStatus::Skipped);
    assert_eq!(metrics[1].status, CheckStatus::Error);
    assert!(metrics.iter().all(|m| m.total_findings == 0));
}

#[test]
fn lint_projection_excludes_rows_from_checks_that_did_not_execute() {
    // An errored lint check still produces a canonical row — the runner or
    // setup diagnostic the generic fallback captured. Counting it contradicted
    // the card the renderer draws for the same check, which says no result was
    // produced.
    let checks = vec![
        lint_check("eslint", CheckStatus::Error),
        lint_check("cargo clippy", CheckStatus::Skipped),
    ];
    let findings = vec![
        lint_finding("eslint", "src/app.ts", None),
        lint_finding("cargo_clippy", "src/main.rs", Some(true)),
    ];

    let metrics = project_lint_metrics(&checks, &findings);

    assert_eq!(metrics.len(), 2);
    assert!(
        metrics.iter().all(|m| m.total_findings == 0
            && m.findings_in_changed_files == 0
            && m.findings_outside_changed_files == 0
            && m.findings_origin_unknown == 0
            && m.changed_files_with_findings.is_empty()),
        "a check reported as not executed must contribute no counted findings"
    );
    assert!(!lint_check_executed(CheckStatus::Error));
    assert!(!lint_check_executed(CheckStatus::Skipped));
    for status in [
        CheckStatus::Passed,
        CheckStatus::Failed,
        CheckStatus::Warnings,
    ] {
        assert!(lint_check_executed(status));
    }
}

#[test]
fn lint_projection_ignores_findings_from_other_checks() {
    let checks = vec![lint_check("cargo clippy", CheckStatus::Warnings)];
    let findings = vec![
        lint_finding("cargo_clippy", "src/main.rs", Some(true)),
        lint_finding("pytest", "tests/test_x.py", None),
    ];

    let metrics = project_lint_metrics(&checks, &findings);

    assert_eq!(metrics[0].total_findings, 1);
}

#[test]
fn lint_projection_ignores_non_lint_checks() {
    let checks = vec![
        lint_check("cargo check", CheckStatus::Passed),
        lint_check("cargo test", CheckStatus::Passed),
    ];

    assert!(project_lint_metrics(&checks, &[]).is_empty());
}

#[test]
fn test_generate_heuristics_gate_result_with_regression() {
    use crate::heuristics::{HeuristicsRegression, HeuristicsResult, HeuristicsSummary};

    let regression = HeuristicsRegression {
        base_scanned_files: None,
        base_sha: "aaaaaaa".to_string(),
        target_sha: "bbbbbbb".to_string(),
        dead_exports_delta: 3,
        cycles_delta: -1,
        dead_parrots_delta: 0,
        base_dead_exports: 2,
        target_dead_exports: 5,
        base_circular_imports: 4,
        target_circular_imports: 3,
        base_dead_parrots: 0,
        target_dead_parrots: 0,
        regression_detected: true,
        improvement_detected: true,
    };

    let heuristics = HeuristicsResult {
        summary: HeuristicsSummary {
            dead_exports: 5,
            circular_imports: 3,
            dead_parrots: 0,
            exact_twins: 0,
            total_files: 20,
            total_loc: 1000,
        },
        regression: Some(regression),
        ..Default::default()
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_heuristics_gate_result(tmp.path(), Some(&heuristics))
        .expect("generate_heuristics_gate_result");

    // Verify the result JSON was written
    let result_path = tmp.path().join("heuristics_loctree.result.json");
    assert!(result_path.exists(), "result JSON should exist");

    let raw = std::fs::read_to_string(&result_path).expect("read result json");
    let value: serde_json::Value = serde_json::from_str(&raw).expect("parse result json");

    // Gate fields
    assert_eq!(value["gate"].as_str(), Some("heuristics_loctree"));
    assert_eq!(value["status"].as_str(), Some("warnings"));
    assert_eq!(value["dead_exports"].as_u64(), Some(5));
    assert_eq!(value["circular_imports"].as_u64(), Some(3));
    assert_eq!(value["unused_symbols"].as_u64(), Some(0));

    // Regression block must be present and correct
    let reg = &value["regression"];
    assert!(!reg.is_null(), "regression field should be present in JSON");
    assert_eq!(reg["dead_exports_delta"].as_i64(), Some(3));
    assert_eq!(reg["cycles_delta"].as_i64(), Some(-1));
    assert_eq!(reg["regression_detected"].as_bool(), Some(true));
    assert_eq!(reg["improvement_detected"].as_bool(), Some(true));
    assert_eq!(reg["base_sha"].as_str(), Some("aaaaaaa"));
    assert_eq!(reg["target_sha"].as_str(), Some("bbbbbbb"));

    // Log file should also mention regression and unused symbols
    let log_path = tmp.path().join("heuristics_loctree.log");
    assert!(log_path.exists(), "log file should exist");
    let log = std::fs::read_to_string(&log_path).expect("read log");
    assert!(
        log.contains("Unused symbols:"),
        "log should contain Unused symbols line"
    );
    assert!(
        log.contains("Regression"),
        "log should contain regression section"
    );
    assert!(
        log.contains("Unused symbols delta:"),
        "log regression should use 'Unused symbols delta' label"
    );
    assert!(log.contains("aaaaaaa"), "log should reference base SHA");
}

fn make_loctree_analysis_fixture(
    total_files: usize,
    dead_exports_count: usize,
    cycles_count: usize,
    unused_symbols_count: usize,
) -> crate::heuristics::LoctreeAnalysis {
    use crate::heuristics::{CycleInfo, DeadExport, DeadParrot, LoctreeAnalysis, TwinsAnalysis};

    let mut analysis = LoctreeAnalysis {
        dead_exports: (0..dead_exports_count)
            .map(|idx| DeadExport {
                file: format!("src/mod_{idx}.rs"),
                symbol: format!("dead_{idx}"),
                line: Some(idx + 1),
                confidence: "high".to_string(),
            })
            .collect(),
        cycles: (0..cycles_count)
            .map(|idx| CycleInfo {
                files: vec![format!("src/a_{idx}.rs"), format!("src/b_{idx}.rs")],
                length: 2,
            })
            .collect(),
        twins: TwinsAnalysis {
            dead_parrots: (0..unused_symbols_count)
                .map(|idx| DeadParrot {
                    file: format!("src/u_{idx}.rs"),
                    symbol: format!("unused_{idx}"),
                    kind: "function".to_string(),
                    line: idx + 1,
                })
                .collect(),
            exact_twins: vec![],
            total_symbols: unused_symbols_count + 10,
        },
        available: true,
        ..Default::default()
    };
    analysis.stats.total_files = total_files;
    analysis.stats.total_loc = total_files * 50;
    analysis
}

#[test]
fn loctree_net_improvement_with_uncompared_identities_passes_without_warning() {
    use crate::heuristics::{HeuristicsRegression, HeuristicsResult, HeuristicsSummary};

    let mut config = create_test_config(PolicyConfig::default());
    config.run_heuristics = true;

    let regression = HeuristicsRegression {
        base_scanned_files: Some(100),
        base_sha: "1111111111111111111111111111111111111111".to_string(),
        target_sha: "2222222222222222222222222222222222222222".to_string(),
        dead_exports_delta: -2,
        cycles_delta: 0,
        dead_parrots_delta: -1,
        base_dead_exports: 252,
        target_dead_exports: 250,
        base_circular_imports: 15,
        target_circular_imports: 15,
        base_dead_parrots: 1220,
        target_dead_parrots: 1219,
        regression_detected: false,
        improvement_detected: true,
    };

    let heuristics = HeuristicsResult {
        loctree: Some(make_loctree_analysis_fixture(100, 250, 15, 1219)),
        summary: HeuristicsSummary {
            total_files: 100,
            total_loc: 5000,
            dead_exports: 250,
            circular_imports: 15,
            dead_parrots: 1219,
            exact_twins: 0,
        },
        analysis_root: Some("/tmp/prview/repo/2222222-1".to_string()),
        analysis_sha: Some("2222222222222222222222222222222222222222".to_string()),
        regression: Some(regression),
        ..Default::default()
    };

    let check = build_heuristics_check(Some(&heuristics), &config);
    assert_eq!(check.status, CheckStatus::Passed);
    assert!(check.output.contains("finding_identities_compared=false"));

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_heuristics_gate_result(tmp.path(), Some(&heuristics))
        .expect("generate_heuristics_gate_result");

    let result: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("heuristics_loctree.result.json"))
            .expect("read result"),
    )
    .expect("parse result");
    assert_eq!(result["status"].as_str(), Some("passed"));
    assert_eq!(result["class"].as_str(), Some("PASS"));
    assert_eq!(
        result["evidence_scope"]["finding_identities_compared"].as_bool(),
        Some(false)
    );
    assert_eq!(
        result["evidence_scope"]["comparison_kind"].as_str(),
        Some("net_count_delta")
    );
    assert_eq!(
        result["regression"]["improvement_detected"].as_bool(),
        Some(true)
    );
    assert_eq!(
        result["regression"]["regression_detected"].as_bool(),
        Some(false)
    );
    let note = result["diagnostic_note"]
        .as_str()
        .expect("diagnostic_note string");
    assert!(note.contains("improvement"), "note: {note}");
    assert!(
        note.contains("finding identities were not compared"),
        "note: {note}"
    );
    let log = std::fs::read_to_string(tmp.path().join("heuristics_loctree.log"))
        .expect("read heuristics_loctree.log");
    assert!(
        log.contains("Finding identities compared: no"),
        "log should document uncompared identities:\n{log}"
    );

    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let coverage = CoverageDelta {
        total_source: 0,
        covered_count: 0,
        pct: None,
        uncovered: vec![],
        covered: vec![],
        non_code_count: 0,
        ghost_tests: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "feature".to_string(),
        commit_id: "2222222222222222222222222222222222222222".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "main".to_string(),
        commit_id: "1111111111111111111111111111111111111111".to_string(),
        is_remote: false,
    }];
    let all_checks = [check];
    let diffs = [source_only_diff(
        &resolved_bases[0].commit_id,
        &resolved_target.commit_id,
    )];
    let ledger = crate::ledger::TaskLedger::new();
    generate_merge_gate(MergeGateInput {
        dir: tmp.path(),
        config: &config,
        ledger: &ledger,
        scope: None,
        checks: &all_checks,
        heuristics: Some(&heuristics),
        inline: &inline,
        breaking: &[],
        rust_api_delta: None,
        coverage: &coverage,
        diffs: &diffs,
        skipped_checks: &[],
        resolved_target: &resolved_target,
        resolved_bases: &resolved_bases,
        clean_comparison: CleanComparison::for_test(false, true),
        snapshot_integrity: None,
    })
    .expect("merge gate");

    let gate: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate"),
    )
    .expect("parse gate");
    let gate_row = gate["checks"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["id"] == "heuristics_loctree"))
        .expect("heuristics_loctree check");
    assert_eq!(gate_row["status"].as_str(), Some("passed"));
    assert_eq!(gate_row["class"].as_str(), Some("PASS"));
    assert_eq!(gate_row["merge_impact"].as_str(), Some("approve"));
    assert_eq!(gate_row["blocking"].as_bool(), Some(false));
    assert_eq!(gate["decision"]["verdict"].as_str(), Some("PASS"));
    assert_eq!(
        gate["decision"]["review_caveats"].as_array().map(Vec::len),
        Some(0),
        "net loctree improvement must not add a review signal: {:?}",
        gate["decision"]["review_caveats"]
    );
    assert_eq!(
        gate["loctree_evidence"]["finding_identities_compared"].as_bool(),
        Some(false)
    );

    generate_pr_review(
        tmp.path(),
        &config,
        &[],
        &all_checks,
        &[],
        &coverage,
        Some(&heuristics),
    )
    .expect("generate_pr_review");
    let pr_review =
        std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read PR_REVIEW.md");
    assert!(
        !pr_review.contains("heuristics_loctree produced warnings"),
        "PR_REVIEW.md must not warn on net improvement:\n{pr_review}"
    );
    assert!(
        !pr_review.contains("## Warnings"),
        "PR_REVIEW.md should have no Warnings section:\n{pr_review}"
    );
    assert!(
        pr_review.contains("net improvement, no regression")
            && pr_review.contains("finding identities not compared"),
        "PR_REVIEW.md should record non-regression delta & uncompared identities:\n{pr_review}"
    );
}

#[test]
fn loctree_zero_delta_no_regression_passes_while_recording_uncompared_identities() {
    use crate::heuristics::{HeuristicsRegression, HeuristicsResult, HeuristicsSummary};

    let mut config = create_test_config(PolicyConfig::default());
    config.run_heuristics = true;

    let regression = HeuristicsRegression {
        base_scanned_files: Some(100),
        base_sha: "1111111111111111111111111111111111111111".to_string(),
        target_sha: "2222222222222222222222222222222222222222".to_string(),
        dead_exports_delta: 0,
        cycles_delta: 0,
        dead_parrots_delta: 0,
        base_dead_exports: 250,
        target_dead_exports: 250,
        base_circular_imports: 15,
        target_circular_imports: 15,
        base_dead_parrots: 1219,
        target_dead_parrots: 1219,
        regression_detected: false,
        improvement_detected: false,
    };

    let heuristics = HeuristicsResult {
        loctree: Some(make_loctree_analysis_fixture(100, 250, 15, 1219)),
        summary: HeuristicsSummary {
            total_files: 100,
            total_loc: 5000,
            dead_exports: 250,
            circular_imports: 15,
            dead_parrots: 1219,
            exact_twins: 0,
        },
        analysis_root: Some("/tmp/prview/repo/2222222-1".to_string()),
        analysis_sha: Some("2222222222222222222222222222222222222222".to_string()),
        regression: Some(regression),
        ..Default::default()
    };

    let check = build_heuristics_check(Some(&heuristics), &config);
    assert_eq!(check.status, CheckStatus::Passed);

    let tmp = tempfile::tempdir().expect("tempdir");
    generate_heuristics_gate_result(tmp.path(), Some(&heuristics))
        .expect("generate_heuristics_gate_result");

    let result: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("heuristics_loctree.result.json"))
            .expect("read result"),
    )
    .expect("parse result");
    assert_eq!(result["status"].as_str(), Some("passed"));
    assert_eq!(result["class"].as_str(), Some("PASS"));
    assert_eq!(
        result["evidence_scope"]["finding_identities_compared"].as_bool(),
        Some(false)
    );
    assert_eq!(
        result["evidence_scope"]["net_counts_unchanged"].as_bool(),
        Some(true)
    );
    assert!(
        result["diagnostic_note"]
            .as_str()
            .is_some_and(|note| note.contains("finding identities were not compared"))
    );
    let log = std::fs::read_to_string(tmp.path().join("heuristics_loctree.log"))
        .expect("read heuristics_loctree.log");
    assert!(
        log.contains("Finding identities compared: no"),
        "log should document uncompared identities:\n{log}"
    );
}

#[test]
fn loctree_metric_regression_still_emits_warnings_and_review_signal() {
    use crate::heuristics::{HeuristicsRegression, HeuristicsResult, HeuristicsSummary};

    for (label, dead_delta, cycles_delta, parrots_delta) in [
        ("dead_exports_increased", 1, 0, -1),
        ("cycles_increased", 0, 1, 0),
        ("unused_symbols_increased", -1, 0, 2),
    ] {
        let mut config = create_test_config(PolicyConfig::default());
        config.run_heuristics = true;

        let target_dead = (10_i64 + dead_delta) as usize;
        let target_cycles = (2_i64 + cycles_delta) as usize;
        let target_parrots = (20_i64 + parrots_delta) as usize;

        let regression = HeuristicsRegression {
            base_scanned_files: Some(50),
            base_sha: "1111111111111111111111111111111111111111".to_string(),
            target_sha: "2222222222222222222222222222222222222222".to_string(),
            dead_exports_delta: dead_delta,
            cycles_delta,
            dead_parrots_delta: parrots_delta,
            base_dead_exports: 10,
            target_dead_exports: target_dead,
            base_circular_imports: 2,
            target_circular_imports: target_cycles,
            base_dead_parrots: 20,
            target_dead_parrots: target_parrots,
            regression_detected: true,
            improvement_detected: dead_delta < 0 || cycles_delta < 0 || parrots_delta < 0,
        };

        let heuristics = HeuristicsResult {
            loctree: Some(make_loctree_analysis_fixture(
                50,
                target_dead,
                target_cycles,
                target_parrots,
            )),
            summary: HeuristicsSummary {
                total_files: 50,
                total_loc: 2500,
                dead_exports: target_dead,
                circular_imports: target_cycles,
                dead_parrots: target_parrots,
                exact_twins: 0,
            },
            analysis_root: Some("/tmp/prview/repo/2222222-1".to_string()),
            analysis_sha: Some("2222222222222222222222222222222222222222".to_string()),
            regression: Some(regression),
            ..Default::default()
        };

        let check = build_heuristics_check(Some(&heuristics), &config);
        assert_eq!(check.status, CheckStatus::Warnings, "{label}");

        let tmp = tempfile::tempdir().expect("tempdir");
        generate_heuristics_gate_result(tmp.path(), Some(&heuristics))
            .expect("generate_heuristics_gate_result");
        let result: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join("heuristics_loctree.result.json"))
                .expect("read result"),
        )
        .expect("parse result");
        assert_eq!(result["status"].as_str(), Some("warnings"), "{label}");
        assert_eq!(result["class"].as_str(), Some("INFO"), "{label}");
        assert_eq!(
            result["regression"]["regression_detected"].as_bool(),
            Some(true),
            "{label}"
        );

        let inline = InlineFindingsSummary {
            cargo_audit: None,
            status: "passed".to_string(),
            findings_count: 0,
            dashboard_findings: vec![],
        };
        let coverage = CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        };
        let resolved_target = ResolvedRef {
            name: "feature".to_string(),
            commit_id: "2222222222222222222222222222222222222222".to_string(),
            is_remote: false,
        };
        let resolved_bases = vec![ResolvedRef {
            name: "main".to_string(),
            commit_id: "1111111111111111111111111111111111111111".to_string(),
            is_remote: false,
        }];
        let all_checks = [check];
        let diffs = [source_only_diff(
            &resolved_bases[0].commit_id,
            &resolved_target.commit_id,
        )];
        let ledger = crate::ledger::TaskLedger::new();
        generate_merge_gate(MergeGateInput {
            dir: tmp.path(),
            config: &config,
            ledger: &ledger,
            scope: None,
            checks: &all_checks,
            heuristics: Some(&heuristics),
            inline: &inline,
            breaking: &[],
            rust_api_delta: None,
            coverage: &coverage,
            diffs: &diffs,
            skipped_checks: &[],
            resolved_target: &resolved_target,
            resolved_bases: &resolved_bases,
            clean_comparison: CleanComparison::for_test(false, true),
            snapshot_integrity: None,
        })
        .expect("merge gate");

        let gate: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate"),
        )
        .expect("parse gate");
        let gate_row = gate["checks"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["id"] == "heuristics_loctree"))
            .expect("heuristics_loctree check");
        assert_eq!(gate_row["status"].as_str(), Some("warnings"), "{label}");
        assert_eq!(gate_row["class"].as_str(), Some("INFO"), "{label}");
        assert_eq!(
            gate["decision"]["verdict"].as_str(),
            Some("CONDITIONAL"),
            "{label}"
        );
        assert!(
            gate["decision"]["review_caveats"]
                .as_array()
                .is_some_and(|caveats| caveats.iter().any(|c| {
                    c.as_str()
                        .is_some_and(|s| s.starts_with("heuristics_loctree returned warnings"))
                })),
            "{label}: {:?}",
            gate["decision"]["review_caveats"]
        );

        generate_pr_review(
            tmp.path(),
            &config,
            &[],
            &all_checks,
            &[],
            &coverage,
            Some(&heuristics),
        )
        .expect("generate_pr_review");
        let pr_review =
            std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read PR_REVIEW.md");
        assert!(
            pr_review.contains("heuristics_loctree produced warnings"),
            "{label}:\n{pr_review}"
        );
    }
}

#[test]
fn loctree_without_regression_baseline_warns_and_marks_comparison_not_available() {
    use crate::heuristics::{HeuristicsResult, HeuristicsSummary};

    for (label, dead, cycles) in [("dead_exports_only", 4, 0), ("cycles_only", 0, 2)] {
        let mut config = create_test_config(PolicyConfig::default());
        config.run_heuristics = true;

        let heuristics = HeuristicsResult {
            loctree: Some(make_loctree_analysis_fixture(40, dead, cycles, 3)),
            summary: HeuristicsSummary {
                total_files: 40,
                total_loc: 2000,
                dead_exports: dead,
                circular_imports: cycles,
                dead_parrots: 3,
                exact_twins: 0,
            },
            analysis_root: Some("/tmp/prview/repo/2222222-1".to_string()),
            analysis_sha: Some("2222222222222222222222222222222222222222".to_string()),
            regression: None,
            ..Default::default()
        };

        let check = build_heuristics_check(Some(&heuristics), &config);
        assert_eq!(check.status, CheckStatus::Warnings, "{label}");
        assert!(!check.output.contains("net_deltas="), "{label}");

        let tmp = tempfile::tempdir().expect("tempdir");
        generate_heuristics_gate_result(tmp.path(), Some(&heuristics))
            .expect("generate_heuristics_gate_result");
        let result: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join("heuristics_loctree.result.json"))
                .expect("read result"),
        )
        .expect("parse result");
        assert_eq!(result["status"].as_str(), Some("warnings"), "{label}");
        assert_eq!(result["class"].as_str(), Some("INFO"), "{label}");
        assert_eq!(
            result["evidence_scope"]["comparison_kind"].as_str(),
            Some("not_available"),
            "{label}"
        );
        for field in [
            "net_counts_unchanged",
            "count_deltas",
            "base_sha",
            "target_sha",
        ] {
            assert!(
                result["evidence_scope"][field].is_null(),
                "{label}: evidence_scope.{field} must be null"
            );
        }
        assert!(
            result["diagnostic_note"]
                .as_str()
                .is_some_and(|n| n.contains("Baseline count comparison unavailable")),
            "{label}: {:?}",
            result["diagnostic_note"]
        );

        let log = std::fs::read_to_string(tmp.path().join("heuristics_loctree.log"))
            .expect("read heuristics_loctree.log");
        assert!(
            log.contains("Finding identities compared: no"),
            "{label}:\n{log}"
        );

        let inline = InlineFindingsSummary {
            cargo_audit: None,
            status: "passed".to_string(),
            findings_count: 0,
            dashboard_findings: vec![],
        };
        let coverage = CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        };
        let resolved_target = ResolvedRef {
            name: "feature".to_string(),
            commit_id: "2222222222222222222222222222222222222222".to_string(),
            is_remote: false,
        };
        let resolved_bases = vec![ResolvedRef {
            name: "main".to_string(),
            commit_id: "1111111111111111111111111111111111111111".to_string(),
            is_remote: false,
        }];
        let all_checks = [check];
        let diffs = [source_only_diff(
            &resolved_bases[0].commit_id,
            &resolved_target.commit_id,
        )];
        let ledger = crate::ledger::TaskLedger::new();
        generate_merge_gate(MergeGateInput {
            dir: tmp.path(),
            config: &config,
            ledger: &ledger,
            scope: None,
            checks: &all_checks,
            heuristics: Some(&heuristics),
            inline: &inline,
            breaking: &[],
            rust_api_delta: None,
            coverage: &coverage,
            diffs: &diffs,
            skipped_checks: &[],
            resolved_target: &resolved_target,
            resolved_bases: &resolved_bases,
            clean_comparison: CleanComparison::for_test(false, true),
            snapshot_integrity: None,
        })
        .expect("merge gate");

        let gate: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate"),
        )
        .expect("parse gate");
        assert_eq!(
            gate["decision"]["verdict"].as_str(),
            Some("CONDITIONAL"),
            "{label}"
        );
        assert_eq!(
            gate["loctree_evidence"]["comparison_kind"].as_str(),
            Some("not_available"),
            "{label}"
        );
        for field in [
            "net_counts_unchanged",
            "count_deltas",
            "base_sha",
            "target_sha",
        ] {
            assert!(
                gate["loctree_evidence"][field].is_null(),
                "{label}: loctree_evidence.{field} must be null"
            );
        }
        assert!(
            gate["decision"]["review_caveats"]
                .as_array()
                .is_some_and(|caveats| caveats.iter().any(|c| {
                    c.as_str().is_some_and(|s| {
                        s.starts_with("heuristics_loctree returned warnings")
                            && s.contains("baseline count comparison unavailable")
                            && !s.contains("net count deltas")
                    })
                })),
            "{label}: {:?}",
            gate["decision"]["review_caveats"]
        );

        generate_pr_review(
            tmp.path(),
            &config,
            &[],
            &all_checks,
            &[],
            &coverage,
            Some(&heuristics),
        )
        .expect("generate_pr_review");
        let pr_review =
            std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read PR_REVIEW.md");
        assert!(
            pr_review.contains("heuristics_loctree produced warnings")
                && pr_review.contains("baseline count comparison unavailable")
                && !pr_review.contains("net count deltas")
                && !pr_review.contains("Loctree structural delta"),
            "{label}:\n{pr_review}"
        );
    }
}

#[test]
fn loctree_unmeasured_baseline_zero_or_none_warns_without_contradictions() {
    use crate::heuristics::{HeuristicsRegression, HeuristicsResult, HeuristicsSummary};

    for (label, base_scanned_files) in [
        ("zero_scanned_files", Some(0)),
        ("unknown_scanned_files", None),
    ] {
        let mut config = create_test_config(PolicyConfig::default());
        config.run_heuristics = true;

        let regression = HeuristicsRegression {
            base_scanned_files,
            base_sha: "1111111111111111111111111111111111111111".to_string(),
            target_sha: "2222222222222222222222222222222222222222".to_string(),
            dead_exports_delta: -2,
            cycles_delta: 0,
            dead_parrots_delta: -1,
            base_dead_exports: 12,
            target_dead_exports: 10,
            base_circular_imports: 2,
            target_circular_imports: 2,
            base_dead_parrots: 5,
            target_dead_parrots: 4,
            regression_detected: false,
            improvement_detected: true,
        };

        let heuristics = HeuristicsResult {
            loctree: Some(make_loctree_analysis_fixture(40, 10, 2, 4)),
            summary: HeuristicsSummary {
                total_files: 40,
                total_loc: 2000,
                dead_exports: 10,
                circular_imports: 2,
                dead_parrots: 4,
                exact_twins: 0,
            },
            analysis_root: Some("/tmp/prview/repo/2222222-1".to_string()),
            analysis_sha: Some("2222222222222222222222222222222222222222".to_string()),
            regression: Some(regression),
            ..Default::default()
        };

        let check = build_heuristics_check(Some(&heuristics), &config);
        assert_eq!(check.status, CheckStatus::Warnings, "{label}");
        assert!(!check.output.contains("net_deltas="), "{label}");

        let tmp = tempfile::tempdir().expect("tempdir");
        generate_heuristics_gate_result(tmp.path(), Some(&heuristics))
            .expect("generate_heuristics_gate_result");

        let result: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join("heuristics_loctree.result.json"))
                .expect("read result"),
        )
        .expect("parse result");
        assert_eq!(result["status"].as_str(), Some("warnings"), "{label}");
        assert_eq!(result["class"].as_str(), Some("INFO"), "{label}");
        assert_eq!(
            result["evidence_scope"]["comparison_kind"].as_str(),
            Some("not_available"),
            "{label}"
        );
        for field in [
            "net_counts_unchanged",
            "count_deltas",
            "base_sha",
            "target_sha",
        ] {
            assert!(
                result["evidence_scope"][field].is_null(),
                "{label}: evidence_scope.{field} must be null"
            );
        }
        assert!(
            result["diagnostic_note"]
                .as_str()
                .is_some_and(|n| n.contains("Baseline count comparison unavailable")),
            "{label}: {:?}",
            result["diagnostic_note"]
        );

        let log = std::fs::read_to_string(tmp.path().join("heuristics_loctree.log"))
            .expect("read heuristics_loctree.log");
        assert!(
            log.contains("Finding identities compared: no"),
            "{label}:\n{log}"
        );
        assert!(
            log.contains("Baseline comparison: unavailable"),
            "{label}:\n{log}"
        );

        let inline = InlineFindingsSummary {
            cargo_audit: None,
            status: "passed".to_string(),
            findings_count: 0,
            dashboard_findings: vec![],
        };
        let coverage = CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        };
        let resolved_target = ResolvedRef {
            name: "feature".to_string(),
            commit_id: "2222222222222222222222222222222222222222".to_string(),
            is_remote: false,
        };
        let resolved_bases = vec![ResolvedRef {
            name: "main".to_string(),
            commit_id: "1111111111111111111111111111111111111111".to_string(),
            is_remote: false,
        }];
        let all_checks = [check];
        let diffs = [source_only_diff(
            &resolved_bases[0].commit_id,
            &resolved_target.commit_id,
        )];
        let ledger = crate::ledger::TaskLedger::new();
        generate_merge_gate(MergeGateInput {
            dir: tmp.path(),
            config: &config,
            ledger: &ledger,
            scope: None,
            checks: &all_checks,
            heuristics: Some(&heuristics),
            inline: &inline,
            breaking: &[],
            rust_api_delta: None,
            coverage: &coverage,
            diffs: &diffs,
            skipped_checks: &[],
            resolved_target: &resolved_target,
            resolved_bases: &resolved_bases,
            clean_comparison: CleanComparison::for_test(false, true),
            snapshot_integrity: None,
        })
        .expect("merge gate");

        let gate: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate"),
        )
        .expect("parse gate");
        let gate_row = gate["checks"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["id"] == "heuristics_loctree"))
            .expect("heuristics_loctree check");
        assert_eq!(gate_row["status"].as_str(), Some("warnings"), "{label}");
        assert_eq!(gate_row["class"].as_str(), Some("INFO"), "{label}");
        assert_eq!(
            gate["decision"]["verdict"].as_str(),
            Some("CONDITIONAL"),
            "{label}"
        );
        assert_eq!(
            gate["loctree_evidence"]["comparison_kind"].as_str(),
            Some("not_available"),
            "{label}"
        );
        for field in [
            "net_counts_unchanged",
            "count_deltas",
            "base_sha",
            "target_sha",
        ] {
            assert!(
                gate["loctree_evidence"][field].is_null(),
                "{label}: loctree_evidence.{field} must be null"
            );
        }
        assert!(
            gate["decision"]["review_caveats"]
                .as_array()
                .is_some_and(|caveats| caveats.iter().any(|c| {
                    c.as_str().is_some_and(|s| {
                        s.starts_with("heuristics_loctree returned warnings")
                            && s.contains("baseline count comparison unavailable")
                            && !s.contains("net count deltas")
                    })
                })),
            "{label}: {:?}",
            gate["decision"]["review_caveats"]
        );

        generate_pr_review(
            tmp.path(),
            &config,
            &[],
            &all_checks,
            &[],
            &coverage,
            Some(&heuristics),
        )
        .expect("generate_pr_review");
        let pr_review =
            std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read PR_REVIEW.md");
        assert!(
            pr_review.contains("heuristics_loctree produced warnings")
                && pr_review.contains("baseline count comparison unavailable")
                && !pr_review.contains("net count deltas")
                && !pr_review.contains("Loctree structural delta"),
            "{label}:\n{pr_review}"
        );
    }
}

// ---- Pre-existing vs introduced quality failure gate tests ----

#[test]
fn quality_failure_summary_has_new_failures_with_introduced() {
    let mut summary = QualityFailureSummary::default();
    push_quality_failure(
        &mut summary,
        "ESLint".to_string(),
        QualityFailureClass::Introduced,
        QualityFailureOrigin::Failure,
    );
    assert!(summary.has_new_failures());
}

#[test]
fn quality_failure_summary_has_new_failures_with_mixed() {
    let mut summary = QualityFailureSummary::default();
    push_quality_failure(
        &mut summary,
        "ESLint".to_string(),
        QualityFailureClass::Mixed,
        QualityFailureOrigin::Failure,
    );
    assert!(summary.has_new_failures());
}

#[test]
fn quality_failure_summary_has_new_failures_with_unclassified() {
    let mut summary = QualityFailureSummary::default();
    push_quality_failure(
        &mut summary,
        "cargo test".to_string(),
        QualityFailureClass::Unclassified,
        QualityFailureOrigin::Failure,
    );
    assert!(summary.has_new_failures());
}

#[test]
fn quality_failure_summary_no_new_failures_when_only_preexisting() {
    let mut summary = QualityFailureSummary::default();
    push_quality_failure(
        &mut summary,
        "Cargo audit".to_string(),
        QualityFailureClass::Preexisting,
        QualityFailureOrigin::Failure,
    );
    push_quality_failure(
        &mut summary,
        "ESLint".to_string(),
        QualityFailureClass::Preexisting,
        QualityFailureOrigin::Failure,
    );
    assert!(!summary.has_new_failures());
    // quality_failures still lists them (backward compat)
    assert_eq!(summary.quality_failures.len(), 2);
}

#[test]
fn quality_failure_summary_no_new_failures_when_empty() {
    let summary = QualityFailureSummary::default();
    assert!(!summary.has_new_failures());
}

#[test]
fn preexisting_failures_do_not_block_gate() {
    let config = test_config_builder()
        .target(Some("feature/preexisting-test"))
        .bases(&["main"])
        .profile(test_js_profile(true))
        .execution_mode(ExecutionMode::Standard)
        .run_tests(false)
        .run_lint(true)
        .do_fetch(false)
        .use_cache(false)
        .create_zip(false)
        .policy(PolicyConfig::default())
        .build();
    let checks = vec![
        CheckResult {
            name: "ESLint".to_string(),
            status: CheckStatus::Failed,
            duration: Duration::from_secs(1),
            output: "src/legacy.ts:5:1: error no-var".to_string(),
            cached: false,
            provenance: None,
        },
        CheckResult {
            name: "Prettier".to_string(),
            status: CheckStatus::Failed,
            duration: Duration::from_secs(1),
            output: "src/old-style.ts:1:1: error formatting".to_string(),
            cached: false,
            provenance: None,
        },
    ];
    // All findings are outside the diff
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "warnings".to_string(),
        findings_count: 2,
        dashboard_findings: vec![
            DashboardFinding {
                file: None,
                line: None,
                level: "error",
                check_name: "ESLint".to_string(),
                check_id: "eslint".to_string(),
                message: "no-var".to_string(),
                in_diff: Some(false),
            },
            DashboardFinding {
                file: None,
                line: None,
                level: "error",
                check_name: "Prettier".to_string(),
                check_id: "prettier".to_string(),
                message: "formatting".to_string(),
                in_diff: Some(false),
            },
        ],
    };
    let resolved_target = ResolvedRef {
        name: "feature/preexisting-test".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];
    let tmp = tempfile::tempdir().expect("tempdir");

    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &checks,
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");
    // Pre-existing failures: quality_pass=true, gate does not block
    assert_eq!(gate["decision"]["quality_pass"].as_bool(), Some(true));
    assert_eq!(gate["decision"]["verdict"].as_str(), Some("PASS"));
    assert_eq!(
        gate["decision"]["merge_recommendation"].as_str(),
        Some("approve")
    );
    // Both appear in quality_failures (backward compat)
    assert_eq!(
        gate["decision"]["quality_failures"]
            .as_array()
            .map(|a| a.len()),
        Some(2)
    );
    // Both classified as pre-existing
    assert_eq!(
        gate["decision"]["preexisting_quality_failures"]
            .as_array()
            .map(|a| a.len()),
        Some(2)
    );
    assert!(
        gate["decision"]["introduced_quality_failures"]
            .as_array()
            .map(|a| a.is_empty())
            .unwrap_or(true)
    );
    // Pre-existing failures surfaced as review caveat
    assert!(
        gate["decision"]["review_caveats"]
            .as_array()
            .is_some_and(|caveats| caveats
                .iter()
                .any(|c| c.as_str().is_some_and(|s| s.contains("Pre-existing"))))
    );
}

#[test]
fn introduced_failures_still_block_gate() {
    let config = test_config_builder()
        .target(Some("feature/introduced-test"))
        .bases(&["main"])
        .profile(test_js_profile(true))
        .execution_mode(ExecutionMode::Standard)
        .run_tests(false)
        .run_lint(true)
        .do_fetch(false)
        .use_cache(false)
        .create_zip(false)
        .policy(PolicyConfig::default())
        .build();
    let checks = vec![CheckResult {
        name: "ESLint".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(1),
        output: "src/new-file.ts:5:1: error no-any".to_string(),
        cached: false,
        provenance: None,
    }];
    // Finding is IN the diff (introduced)
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "warnings".to_string(),
        findings_count: 1,
        dashboard_findings: vec![DashboardFinding {
            file: None,
            line: None,
            level: "error",
            check_name: "ESLint".to_string(),
            check_id: "eslint".to_string(),
            message: "no-any".to_string(),
            in_diff: Some(true),
        }],
    };
    let resolved_target = ResolvedRef {
        name: "feature/introduced-test".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];
    let tmp = tempfile::tempdir().expect("tempdir");

    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &checks,
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");

    // Introduced failures: quality_pass=false, gate blocks
    assert_eq!(gate["decision"]["quality_pass"].as_bool(), Some(false));
    assert_eq!(
        gate["decision"]["introduced_quality_failures"]
            .as_array()
            .map(|a| a.len()),
        Some(1)
    );
    assert!(
        gate["decision"]["preexisting_quality_failures"]
            .as_array()
            .map(|a| a.is_empty())
            .unwrap_or(true)
    );
    // Introduced failures map to an explicit review verdict, not a soft green.
    assert_eq!(gate["decision"]["verdict"].as_str(), Some("CONDITIONAL"));
    assert_eq!(
        gate["decision"]["merge_recommendation"].as_str(),
        Some("review_required")
    );
}

#[test]
fn mixed_failures_include_both_preexisting_and_introduced_in_output() {
    let config = test_config_builder()
        .target(Some("feature/mixed-test"))
        .bases(&["main"])
        .profile(test_js_profile(true))
        .execution_mode(ExecutionMode::Standard)
        .run_tests(false)
        .run_lint(true)
        .do_fetch(false)
        .use_cache(false)
        .create_zip(false)
        .policy(PolicyConfig::default())
        .build();
    let checks = vec![
        CheckResult {
            name: "ESLint".to_string(),
            status: CheckStatus::Failed,
            duration: Duration::from_secs(1),
            output: "src/new.ts:1: error\nsrc/old.ts:1: error".to_string(),
            cached: false,
            provenance: None,
        },
        CheckResult {
            name: "Prettier".to_string(),
            status: CheckStatus::Failed,
            duration: Duration::from_secs(1),
            output: "src/legacy.ts:1: error".to_string(),
            cached: false,
            provenance: None,
        },
    ];
    // ESLint has findings both in and out of diff (mixed)
    // Prettier has findings only out of diff (pre-existing)
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "warnings".to_string(),
        findings_count: 3,
        dashboard_findings: vec![
            DashboardFinding {
                file: None,
                line: None,
                level: "error",
                check_name: "ESLint".to_string(),
                check_id: "eslint".to_string(),
                message: "new error".to_string(),
                in_diff: Some(true),
            },
            DashboardFinding {
                file: None,
                line: None,
                level: "error",
                check_name: "ESLint".to_string(),
                check_id: "eslint".to_string(),
                message: "old error".to_string(),
                in_diff: Some(false),
            },
            DashboardFinding {
                file: None,
                line: None,
                level: "error",
                check_name: "Prettier".to_string(),
                check_id: "prettier".to_string(),
                message: "formatting".to_string(),
                in_diff: Some(false),
            },
        ],
    };
    let resolved_target = ResolvedRef {
        name: "feature/mixed-test".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: true,
    }];
    let tmp = tempfile::tempdir().expect("tempdir");

    generate_merge_gate_test!(
        tmp.path(),
        &config,
        &checks,
        None,
        &inline,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let raw = std::fs::read_to_string(tmp.path().join("MERGE_GATE.json")).expect("read gate");
    let gate: serde_json::Value = serde_json::from_str(&raw).expect("parse gate");

    // Mixed ESLint has new findings so quality_pass = false
    assert_eq!(gate["decision"]["quality_pass"].as_bool(), Some(false));
    // ESLint is mixed, Prettier is pre-existing
    assert_eq!(
        gate["decision"]["mixed_quality_failures"]
            .as_array()
            .map(|a| a.len()),
        Some(1)
    );
    assert_eq!(
        gate["decision"]["preexisting_quality_failures"]
            .as_array()
            .map(|a| a.len()),
        Some(1)
    );
    // Both appear in quality_failures (backward compat)
    assert_eq!(
        gate["decision"]["quality_failures"]
            .as_array()
            .map(|a| a.len()),
        Some(2)
    );
    // Details show both classifications
    let details = gate["decision"]["quality_failure_details"]
        .as_array()
        .expect("details array");
    assert!(
        details
            .iter()
            .any(|d| d["name"] == "ESLint" && d["classification"] == "mixed")
    );
    assert!(
        details
            .iter()
            .any(|d| d["name"] == "Prettier" && d["classification"] == "pre-existing")
    );
}

/// The narrative explains each suite's scope. The summary links to it.
#[test]
fn the_narrative_states_the_test_scope_in_every_mode() {
    use crate::checks::scope::{ExecutedScope, ScopeDecision, ScopeDecisions};

    fn scoped_result(name: &str, status: CheckStatus, executed: ExecutedScope) -> CheckResult {
        CheckResult {
            name: name.to_string(),
            status,
            duration: Duration::from_secs(1),
            output: String::new(),
            cached: false,
            provenance: Some(crate::checks::CheckProvenance {
                command: "cargo test".to_string(),
                tool_version: None,
                cwd: ".".to_string(),
                target_sha: None,
                tree_state: None,
                exit_code: Some(0),
                executed_scope: Some(executed),
                started_at: String::new(),
                finished_at: String::new(),
                hard_fail_signatures: Vec::new(),
                cache_key: None,
            }),
        }
    }

    fn rendered(decisions: ScopeDecisions, checks: &[CheckResult]) -> (String, String) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = create_test_config(PolicyConfig::default());
        config.test_scope = Some(decisions);
        generate_pr_review(
            tmp.path(),
            &config,
            &[],
            checks,
            &[],
            &CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            None,
        )
        .expect("pr review");
        generate_review_summary(tmp.path(), &[]).expect("review summary");
        (
            fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read review"),
            fs::read_to_string(tmp.path().join("REVIEW_SUMMARY.md")).expect("read summary"),
        )
    }

    let escalation = "manifest or lockfile changed: Cargo.lock";
    let (review, summary) = rendered(
        ScopeDecisions {
            cargo: ScopeDecision::Full {
                reason: escalation.to_string(),
                inputs: Some(3),
            },
            vitest: ScopeDecision::ChangeScoped {
                inputs: 1,
                selected: vec!["src/math.js".to_string()],
                universe: None,
                selector_inputs: vec!["src/math.js".to_string()],
            },
            non_participating: Vec::new(),
        },
        &[
            scoped_result(
                "Cargo test",
                CheckStatus::Passed,
                ExecutedScope::Full {
                    reason: escalation.to_string(),
                },
            ),
            scoped_result(
                "Vitest",
                CheckStatus::Passed,
                ExecutedScope::ChangeScoped {
                    selected: 1,
                    selector: "related --run src/math.js".to_string(),
                },
            ),
        ],
    );
    assert!(!summary.contains("## Test Scope"));
    assert!(
        review.contains(&format!("Cargo test: full run ({escalation}).")),
        "the full run must name what widened it:\n{review}"
    );
    assert!(
        review.contains("Vitest: change-scoped — 1 test file related to the diff ran."),
        "a narrowed run must say how much ran, in test files:\n{review}"
    );

    let (review, summary) = rendered(
        ScopeDecisions {
            cargo: ScopeDecision::ChangeScoped {
                inputs: 2,
                selected: Vec::new(),
                universe: Some(2),
                selector_inputs: Vec::new(),
            },
            vitest: ScopeDecision::Full {
                reason: escalation.to_string(),
                inputs: Some(2),
            },
            non_participating: Vec::new(),
        },
        &[scoped_result(
            "Cargo test",
            CheckStatus::Skipped,
            ExecutedScope::NothingSelected,
        )],
    );
    assert!(!summary.contains("## Test Scope"));
    assert!(
        review.contains("Cargo test: skipped — no tests related to the change."),
        "an empty selection is a skip, and must never read as a pass:\n{review}"
    );
    assert!(
        !review.contains("Vitest:"),
        "a check with no executed result has no run to describe:\n{review}"
    );
}

// ── generate_review_summary tests ─────────────────────────────────

#[test]
fn review_summary_includes_gate_and_checks() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();

    // Create expected input files
    fs::create_dir_all(out.join("00_summary")).unwrap();
    fs::write(
        out.join("00_summary/MERGE_GATE.json"),
        r#"{"decision": {"verdict": "PASS", "decision_reason": "all checks green"}}"#,
    )
    .unwrap();
    fs::write(
        out.join("PR_REVIEW.md"),
        "# PR Review\n\nLooks good overall.\n",
    )
    .unwrap();

    fs::create_dir_all(out.join("30_context")).unwrap();
    fs::write(out.join("30_context/PATTERN_SCAN.json"), "{}").unwrap();
    fs::write(out.join("30_context/DEPS_DELTA.json"), "{}").unwrap();
    fs::write(out.join("report.json"), "{}").unwrap();

    generate_review_summary(out, &[]).unwrap();

    let summary = fs::read_to_string(out.join("REVIEW_SUMMARY.md")).unwrap();
    assert!(summary.contains("# PR Review Summary"));
    assert!(summary.contains("## Gate Decision"));
    assert!(summary.contains("PASS"));
    assert!(summary.contains("## Review"));
    assert!(!summary.contains("Looks good overall"));
    assert!(summary.contains("PR_REVIEW.md"));
    assert!(summary.contains("## Available Artifacts"));
    assert!(!summary.contains("## Artifact Map"));
    assert!(summary.contains("PATTERN_SCAN.json"));
    assert!(summary.contains("DEPS_DELTA.json"));
}

#[test]
fn review_summary_handles_missing_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();

    // No input files exist — function should still succeed
    generate_review_summary(out, &[]).unwrap();

    let summary = fs::read_to_string(out.join("REVIEW_SUMMARY.md")).unwrap();
    assert!(summary.contains("# PR Review Summary"));
    assert!(!summary.contains("## Available Artifacts"));
    // Should NOT have Gate/Review/Artifact Map sections
    assert!(
        !summary.contains("## Gate Decision"),
        "No gate section when MERGE_GATE.json is missing"
    );
    assert!(
        !summary.contains("## Review"),
        "No review section when PR_REVIEW.md is missing"
    );
    assert!(!summary.contains("## Artifact Map"));
}

#[test]
fn review_summary_partial_sources_gate_only() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();

    // Only MERGE_GATE.json present
    fs::create_dir_all(out.join("00_summary")).unwrap();
    fs::write(
        out.join("00_summary/MERGE_GATE.json"),
        r#"{"decision": {"verdict": "BLOCK", "decision_reason": "tests failed"}}"#,
    )
    .unwrap();

    generate_review_summary(out, &[]).unwrap();

    let summary = fs::read_to_string(out.join("REVIEW_SUMMARY.md")).unwrap();
    assert!(summary.contains("## Gate Decision"));
    assert!(summary.contains("BLOCK"));
    assert!(
        !summary.contains("## Review"),
        "No review section when PR_REVIEW.md is missing"
    );
    assert!(!summary.contains("## Artifact Map"));
}

#[test]
fn review_summary_preserves_each_available_artifact() {
    let artifacts = [
        "30_context/PATTERN_SCAN.json",
        "30_context/DEPS_DELTA.json",
        "30_context/cargo-sbom.txt",
        "30_context/npm-sbom.txt",
        "30_context/INLINE_FINDINGS.sarif",
    ];
    for present in artifacts {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::create_dir(tmp.path().join("30_context")).unwrap();
        fs::write(tmp.path().join(present), "fixture").unwrap();
        generate_review_summary(tmp.path(), &[]).unwrap();
        let summary = fs::read_to_string(tmp.path().join("REVIEW_SUMMARY.md")).unwrap();
        assert!(!summary.contains("## Artifact Map"));
        assert_eq!(summary.matches("## Available Artifacts").count(), 1);
        for artifact in artifacts {
            assert_eq!(summary.contains(artifact), artifact == present);
        }
    }
}

#[test]
fn test_regression_signal_rs_conflict() {
    // prview uses a split signal/ module directory. If signal.rs gets recreated
    // (e.g. by a bad merge or branch switch), the Rust compiler will fail with
    // "file for module `signal` found at both signal.rs and signal/mod.rs".
    // This test ensures signal.rs does not exist in the source tree alongside signal/mod.rs.
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
    let src_dir = std::path::Path::new(&manifest_dir)
        .join("src")
        .join("artifacts");
    let signal_dir = src_dir.join("signal");
    let signal_rs = src_dir.join("signal.rs");

    if signal_dir.is_dir() {
        assert!(
            !signal_rs.exists(),
            "CRITICAL REGRESSION: Both `signal/` directory and `signal.rs` file exist! \
                This causes a Rust compilation error. Delete `signal.rs`."
        );
    }
}

// ── run_sanity_checks: timings_outputs_present (TOOLING-10) ──────────

/// Build a minimal valid out_dir (required files + a RUN.json with the
/// given `context_commands` / `context_artifacts`) for sanity testing.
fn write_sanity_run(out_dir: &Path, run_extra: serde_json::Value) {
    let summary = out_dir.join("00_summary");
    fs::create_dir_all(&summary).unwrap();
    fs::write(summary.join("system_meta.txt"), "meta").unwrap();
    fs::write(summary.join("git_meta.txt"), "git").unwrap();
    fs::write(summary.join("MANIFEST.json"), r#"{"files":[]}"#).unwrap();
    let mut run = serde_json::json!({ "checks": [] });
    if let serde_json::Value::Object(extra) = run_extra {
        for (k, v) in extra {
            run[k] = v;
        }
    }
    fs::write(
        summary.join("RUN.json"),
        serde_json::to_string_pretty(&run).unwrap(),
    )
    .unwrap();
}

#[test]
fn sanity_flags_completed_context_command_with_missing_output() {
    let tmp = tempfile::TempDir::new().unwrap();
    write_sanity_run(
        tmp.path(),
        serde_json::json!({
            "context_commands": [{
                "label": "ai-index",
                "artifact": "30_context/AI_INDEX.md",
                "status": "completed",
                "duration_secs": 0.1,
            }]
        }),
    );

    let result = run_sanity_checks(tmp.path()).unwrap();
    assert!(
        result
            .failures
            .iter()
            .any(|f| f.contains("ai-index") && f.contains("AI_INDEX.md")),
        "missing completed-command output must be flagged, got: {:?}",
        result.failures
    );
    let sanity_text = fs::read_to_string(tmp.path().join("00_summary/SANITY.json")).unwrap();
    let sanity: serde_json::Value = serde_json::from_str(&sanity_text).unwrap();
    let check = sanity["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "timings_outputs_present")
        .expect("timings_outputs_present check present");
    assert_eq!(check["passed"], false);
}

#[test]
fn sanity_passes_when_completed_command_output_exists() {
    let tmp = tempfile::TempDir::new().unwrap();
    write_sanity_run(
        tmp.path(),
        serde_json::json!({
            "context_commands": [{
                "label": "ai-index",
                "artifact": "30_context/AI_INDEX.md",
                "status": "completed",
                "duration_secs": 0.1,
            }]
        }),
    );
    let ctx = tmp.path().join("30_context");
    fs::create_dir_all(&ctx).unwrap();
    fs::write(ctx.join("AI_INDEX.md"), "# index").unwrap();

    let result = run_sanity_checks(tmp.path()).unwrap();
    let sanity_text = fs::read_to_string(tmp.path().join("00_summary/SANITY.json")).unwrap();
    let sanity: serde_json::Value = serde_json::from_str(&sanity_text).unwrap();
    let check = sanity["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "timings_outputs_present")
        .expect("timings_outputs_present check present");
    assert_eq!(
        check["passed"], true,
        "existing output must pass; failures: {:?}",
        result.failures
    );
}

#[test]
fn invalid_sanity_is_rejected_before_publication_helper() {
    let sanity = SanityResult {
        valid: false,
        checks_run: 5,
        checks_passed: 4,
        failures: vec!["completed context artifact is missing".to_owned()],
    };
    let publication_started = std::cell::Cell::new(false);

    let result = (|| -> Result<()> {
        ensure_sanity_valid(&sanity)?;
        publication_started.set(true);
        Ok(())
    })();

    let error = result.expect_err("invalid SANITY must abort finalization");
    assert!(error.to_string().contains("4/5 checks passed"));
    assert!(error.to_string().contains("context artifact is missing"));
    assert!(!publication_started.get());

    let production = include_str!("mod.rs");
    let sanity_guard = production
        .find("ensure_sanity_valid(&sanity)?")
        .expect("production sanity guard");
    let zip = production
        .find("if config.create_zip")
        .expect("ZIP finalization");
    let publication = production
        .find("begin_latest_publication(&publication, &out_dir)")
        .expect("publication helper");
    assert!(sanity_guard < zip);
    assert!(sanity_guard < publication);
}

#[test]
fn sanity_ignores_timed_out_command_with_missing_output() {
    // A timed-out command legitimately may not have written its artifact.
    let tmp = tempfile::TempDir::new().unwrap();
    write_sanity_run(
        tmp.path(),
        serde_json::json!({
            "context_commands": [{
                "label": "slow-cmd",
                "artifact": "30_context/slow.log",
                "status": "timed_out",
                "duration_secs": 30.0,
            }]
        }),
    );

    let result = run_sanity_checks(tmp.path()).unwrap();
    assert!(
        !result.failures.iter().any(|f| f.contains("slow-cmd")),
        "timed-out command must not be flagged for missing output"
    );
}

#[test]
fn sanity_clean_run_still_requires_failures_summary() {
    // FAILURES_SUMMARY.md is now written on every run (clean runs get a stub),
    // so even a clean run's "MERGE_GATE + FAILURES_SUMMARY" timing label must
    // flag the file when it is absent. The former conditional exemption is gone.
    let tmp = tempfile::TempDir::new().unwrap();
    write_sanity_run(
        tmp.path(),
        serde_json::json!({
            "timings": [{ "label": "MERGE_GATE + FAILURES_SUMMARY", "secs": 0.1 }]
        }),
    );
    // MERGE_GATE.json exists (always generated); FAILURES_SUMMARY.md does not.
    fs::write(
        tmp.path().join("00_summary/MERGE_GATE.json"),
        r#"{"decision":{}}"#,
    )
    .unwrap();
    // A passing quality gate result, no failures — yet the summary is required.
    let quality = tmp.path().join("20_quality");
    fs::create_dir_all(&quality).unwrap();
    fs::write(quality.join("clippy.result.json"), r#"{"status":"passed"}"#).unwrap();

    let result = run_sanity_checks(tmp.path()).unwrap();
    assert!(
        result
            .failures
            .iter()
            .any(|f| f.contains("FAILURES_SUMMARY.md")),
        "clean run with missing FAILURES_SUMMARY.md must be flagged, got: {:?}",
        result.failures
    );
}

#[test]
fn sanity_run_with_failures_still_requires_failures_summary() {
    // When a check failed, FAILURES_SUMMARY.md IS generated; if it is missing
    // the timing-output invariant must still catch it.
    let tmp = tempfile::TempDir::new().unwrap();
    write_sanity_run(
        tmp.path(),
        serde_json::json!({
            "timings": [{ "label": "MERGE_GATE + FAILURES_SUMMARY", "secs": 0.1 }]
        }),
    );
    fs::write(
        tmp.path().join("00_summary/MERGE_GATE.json"),
        r#"{"decision":{}}"#,
    )
    .unwrap();
    let quality = tmp.path().join("20_quality");
    fs::create_dir_all(&quality).unwrap();
    fs::write(quality.join("clippy.result.json"), r#"{"status":"failed"}"#).unwrap();

    let result = run_sanity_checks(tmp.path()).unwrap();
    assert!(
        result
            .failures
            .iter()
            .any(|f| f.contains("FAILURES_SUMMARY.md")),
        "failed run with missing FAILURES_SUMMARY.md must be flagged, got: {:?}",
        result.failures
    );
}

#[test]
fn sanity_flags_generated_context_artifact_with_missing_file() {
    let tmp = tempfile::TempDir::new().unwrap();
    write_sanity_run(
        tmp.path(),
        serde_json::json!({
            "context_artifacts": [{
                "key": "loctree",
                "path": "30_context/loctree.json",
                "generated": true,
                "recommended": true,
                "reason": "",
            }]
        }),
    );

    let result = run_sanity_checks(tmp.path()).unwrap();
    assert!(
        result
            .failures
            .iter()
            .any(|f| f.contains("loctree") && f.contains("loctree.json")),
        "generated-but-missing artifact must be flagged, got: {:?}",
        result.failures
    );
}

// ── run_sanity_checks: gate_status_consistency (PR #13 review, thread 3512836502) ──

/// Build a pack whose gate claims `passed` while its log carries a hard-fail
/// signature — the contradiction gate_status_consistency must catch.
fn write_gate_status_mismatch_pack(out: &Path) {
    let summary = out.join("00_summary");
    fs::create_dir_all(&summary).unwrap();
    fs::write(summary.join("system_meta.txt"), "meta").unwrap();
    fs::write(summary.join("git_meta.txt"), "git").unwrap();
    fs::write(summary.join("MANIFEST.json"), r#"{"files":[]}"#).unwrap();
    fs::write(summary.join("RUN.json"), r#"{"checks":[]}"#).unwrap();
    let quality = out.join("20_quality");
    fs::create_dir_all(&quality).unwrap();
    fs::write(quality.join("clippy.result.json"), r#"{"status":"passed"}"#).unwrap();
    fs::write(
        quality.join("clippy.log"),
        "thread 'main' panicked at src/x.rs:1:1:\nboom\n",
    )
    .unwrap();
}

#[test]
fn sanity_gate_status_consistency_catches_passed_gate_with_failing_log() {
    let tmp = tempfile::TempDir::new().unwrap();
    write_gate_status_mismatch_pack(tmp.path());
    let result = run_sanity_checks(tmp.path()).unwrap();
    assert!(
        result
            .failures
            .iter()
            .any(|f| f.contains("clippy") && f.contains("hard fail signatures")),
        "passed gate with a hard-fail log must be flagged, got: {:?}",
        result.failures
    );
}

#[test]
fn sanity_gate_status_consistency_reads_logs_under_relative_out_dir() {
    // Regression: with a RELATIVE out_dir (`prview -o ./rel`, config passes it
    // through un-canonicalized), passing an absolute / re-prefixed `requested`
    // to read_to_string_within double-prefixed the path, so the log was never
    // read and this check silently failed open. It must now read the log and
    // catch the same contradiction the absolute case catches.
    //
    // Use a RELATIVE path under `target/` (git-ignored, safe) instead of
    // mutating the process-global cwd — chdir in a parallel suite is flaky and
    // can break any concurrently-running test that resolves relative paths.
    let rel = Path::new("target/tmp_sanity_relative_out_dir");
    if rel.exists() {
        fs::remove_dir_all(rel).unwrap();
    }
    write_gate_status_mismatch_pack(rel);
    let result = run_sanity_checks(rel);
    let _ = fs::remove_dir_all(rel);
    let result = result.unwrap();
    assert!(
        result
            .failures
            .iter()
            .any(|f| f.contains("clippy") && f.contains("hard fail signatures")),
        "under a relative out_dir the log must still be read and the mismatch flagged, got: {:?}",
        result.failures
    );
}

#[test]
fn standard_review_html_renders_markdown_through_mdrender() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();

    let fixture = "\
# Review Summary

Some **bold** narrative with `inline code`.

- [x] done
- [ ] pending

| Check | Status |
|-------|--------|
| Build | Passed |

> [!WARNING]
> Careful here.

```rust
fn main() {
    println!(\"hi\");
}
```

Trailing <script>alert('xss')</script> injection.
";
    fs::write(out.join("REVIEW_SUMMARY.md"), fixture).expect("write REVIEW_SUMMARY.md");

    generate_standard_review_html(out).expect("generate_standard_review_html");
    let html = std::fs::read_to_string(out.join("review.html")).expect("read review.html");

    // Renderer wrapper + scoped stylesheet are present.
    assert!(html.contains("<div class=\"mdr\">"), "mdr wrapper missing");
    assert!(
        html.contains(".mdr .markdown-alert"),
        "mdr stylesheet missing"
    );

    // GFM constructs survive into the export.
    assert!(html.contains("<th>Check</th>"), "table header missing");
    assert!(
        html.contains("contains-task-list"),
        "task-list class missing"
    );
    assert!(
        html.contains("markdown-alert markdown-alert-warning"),
        "warning callout missing"
    );

    // syntect inline highlighting (self-contained span styles).
    assert!(
        html.contains("<span style=\"color:#"),
        "fenced-code highlight spans missing"
    );

    // Sanitization: the injected script must not survive.
    assert!(
        !html.contains("<script"),
        "script tag leaked into review.html"
    );
    assert!(!html.contains("alert('xss')"), "script body leaked");
}

// ── 00_summary/PROVENANCE.json ─────────────────────────────────────────────

fn provenance_fixture_repo() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().expect("tempdir");
    run_git_fixture(tmp.path(), &["init", "-q", "-b", "main"]);
    let head = write_commit_fixture(tmp.path(), "own.rs", "pub fn own() -> u8 { 1 }\n");
    (tmp, head)
}

fn provenance_check(name: &str, cached: bool, provenance: Option<CheckProvenance>) -> CheckResult {
    CheckResult {
        name: name.to_string(),
        status: CheckStatus::Passed,
        duration: Duration::from_secs(1),
        output: String::new(),
        cached,
        provenance,
    }
}

fn snapshot_provenance(target_sha: &str) -> CheckProvenance {
    CheckProvenance {
        command: "cargo check".to_string(),
        tool_version: None,
        cwd: "[external]/snapshot".to_string(),
        target_sha: Some(target_sha.to_string()),
        tree_state: Some(crate::checks::TreeState::Snapshot),
        exit_code: Some(0),
        started_at: "2026-08-22T10:00:00+02:00".to_string(),
        finished_at: "2026-08-22T10:00:01+02:00".to_string(),
        hard_fail_signatures: vec![],
        cache_key: Some("commit-deadbeef".to_string()),
        executed_scope: None,
    }
}

fn write_provenance_fixture(
    repo_root: &Path,
    out: &Path,
    checks: &[CheckResult],
) -> serde_json::Value {
    let diff = Diff {
        base: "origin/main".to_string(),
        target: "feature/provenance".to_string(),
        base_commit_id: PROVENANCE_BASE_TIP.to_string(),
        target_commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        files: vec![],
        stats: DiffStats::default(),
        commits: vec![],
    };
    write_provenance_fixture_with_diffs(repo_root, out, checks, &[diff])
}

/// Base tip the operator names, distinct from the merge base a diverged branch
/// is actually diffed against.
const PROVENANCE_BASE_TIP: &str = "def5678def5678def5678def5678def5678de";

fn write_provenance_fixture_with_diffs(
    repo_root: &Path,
    out: &Path,
    checks: &[CheckResult],
    diffs: &[Diff],
) -> serde_json::Value {
    write_provenance_fixture_with_skips(repo_root, out, checks, &[], diffs)
}

fn write_provenance_fixture_with_skips(
    repo_root: &Path,
    out: &Path,
    checks: &[CheckResult],
    skipped_checks: &[crate::checks::SkippedCheck],
    diffs: &[Diff],
) -> serde_json::Value {
    let worktree = capture_worktree_provenance(repo_root);
    write_provenance_fixture_with_capture(out, checks, skipped_checks, diffs, &worktree)
}

fn write_provenance_fixture_with_capture(
    out: &Path,
    checks: &[CheckResult],
    skipped_checks: &[crate::checks::SkippedCheck],
    diffs: &[Diff],
    worktree: &WorktreeProvenance,
) -> serde_json::Value {
    let resolved_target = ResolvedRef {
        name: "feature/provenance".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "origin/main".to_string(),
        commit_id: PROVENANCE_BASE_TIP.to_string(),
        is_remote: true,
    }];

    // The fixture runs the real detector, so a contradiction planted in a
    // check row reaches PROVENANCE.json exactly as it would in a live run.
    let contradictions = detect_provenance_contradictions(
        RunProvenance {
            target_sha: &resolved_target.commit_id,
            operator_worktree_clean: worktree.clean,
        },
        checks,
    );

    generate_provenance_json(ProvenanceJsonInput {
        review_range: &ReviewRange::assess(
            &crate::config::test_config(),
            false,
            &resolved_target,
            &resolved_bases,
            diffs,
        ),
        dir: out,
        checks,
        skipped_checks,
        diffs,
        resolved_target: &resolved_target,
        resolved_bases: &resolved_bases,
        worktree_clean: worktree.clean,
        used_for_analysis: None,
        worktree_status_digest: worktree.status_digest.as_deref(),
        worktree_head_sha: worktree.head_sha.as_deref(),
        contradictions: &contradictions,
    })
    .expect("generate_provenance_json");

    serde_json::from_str(
        &fs::read_to_string(out.join("PROVENANCE.json")).expect("read PROVENANCE.json"),
    )
    .expect("parse PROVENANCE.json")
}

#[test]
fn provenance_json_records_pack_level_substrate() {
    let (repo_tmp, head) = provenance_fixture_repo();
    let out = tempfile::tempdir().expect("out tempdir");

    let checks = [
        provenance_check("Cargo check", false, Some(snapshot_provenance("abc1234"))),
        // A cache hit replays the ORIGINAL execution's provenance; only the
        // cached flag separates it from a fresh run.
        provenance_check("Clippy", true, Some(snapshot_provenance("abc1234"))),
        // A check with no provenance at all must still appear, with nulls —
        // silence about a gate is exactly what this file exists to prevent.
        provenance_check("heuristics_loctree", false, None),
    ];

    let json = write_provenance_fixture(repo_tmp.path(), out.path(), &checks);

    assert_eq!(json["schema_version"], "2.0");
    assert_eq!(json["target_sha"], "abc1234abc1234abc1234abc1234abc1234ab");
    assert_eq!(json["base_sha"], "def5678def5678def5678def5678def5678de");
    assert_eq!(json["worktree_head_sha"], head);
    assert!(json.get("head_sha").is_none());
    assert!(json.get("worktree").is_none());
    assert_eq!(json["operator_worktree"]["clean"], true);
    assert!(
        json["operator_worktree"]["status_digest"]
            .as_str()
            .expect("digest")
            .starts_with("sha256:"),
        "clean tree must still carry a digest of its (empty) status"
    );

    let rows = json["checks"].as_array().expect("checks array");
    assert_eq!(rows.len(), 3, "every check gets a row");

    let cargo = &rows[0];
    assert_eq!(cargo["id"], check_id_from_name("Cargo check"));
    assert_eq!(cargo["cwd"], "[external]/snapshot");
    assert_eq!(cargo["target_sha"], "abc1234");
    assert_eq!(cargo["tree_state"], "snapshot");
    assert_eq!(cargo["started_at"], "2026-08-22T10:00:00+02:00");
    assert_eq!(cargo["cached"], false);

    let clippy = &rows[1];
    assert_eq!(clippy["cached"], true);
    assert_eq!(
        clippy["tree_state"], "snapshot",
        "a cache hit must carry the substrate it was produced on"
    );

    let heuristics = &rows[2];
    assert!(heuristics["cwd"].is_null());
    assert!(heuristics["tree_state"].is_null());

    // Rows that agree still record that they were compared: "checked and
    // consistent" must not read like "nothing was checked".
    assert_eq!(
        json["consistency"]["contradictions"]
            .as_array()
            .expect("contradictions array")
            .len(),
        0
    );
    assert_eq!(json["consistency"]["comparisons"], 1);
}

/// PROVENANCE.json states the substrate twice — once for the run, once per
/// check. When the two disagree the file must SAY so; before this the reader
/// was left to notice that `operator_worktree.clean` and a `local-dirty` row
/// described the same tree.
#[test]
fn provenance_json_names_a_substrate_contradiction() {
    let (repo_tmp, _head) = provenance_fixture_repo();
    let out = tempfile::tempdir().expect("out tempdir");

    let mut dirty_local = snapshot_provenance("abc1234");
    dirty_local.cwd = repo_tmp.path().display().to_string();
    dirty_local.tree_state = Some(crate::checks::TreeState::LocalDirty);
    let checks = [provenance_check("Cargo check", false, Some(dirty_local))];

    let json = write_provenance_fixture(repo_tmp.path(), out.path(), &checks);

    assert_eq!(json["operator_worktree"]["clean"], true);
    let contradictions = json["consistency"]["contradictions"]
        .as_array()
        .expect("contradictions array");
    assert_eq!(contradictions.len(), 1);
    let row = &contradictions[0];
    assert_eq!(row["code"], "PROVENANCE_CONTRADICTION");
    assert_eq!(row["kind"], "operator-worktree-state");
    assert_eq!(row["check_id"], check_id_from_name("Cargo check"));
    assert_eq!(row["field"], "operator_worktree.clean");
    assert_eq!(row["run_value"], "clean");
    assert_eq!(row["check_value"], "local-dirty");
    assert!(
        row["explanation"]
            .as_str()
            .expect("explanation")
            .contains("two different states"),
        "the row must explain the disagreement in words: {row}"
    );
}

#[test]
fn provenance_json_keeps_captured_operator_head_after_checkout_moves() {
    let (repo_tmp, before) = provenance_fixture_repo();
    let captured = capture_worktree_provenance(repo_tmp.path());
    let after = write_commit_fixture(repo_tmp.path(), "later.rs", "pub fn later() {}\n");
    assert_ne!(before, after);

    let out = tempfile::tempdir().expect("out tempdir");
    let json = write_provenance_fixture_with_capture(out.path(), &[], &[], &[], &captured);
    assert_eq!(json["worktree_head_sha"], before);
    assert_ne!(json["worktree_head_sha"], after);
    assert_eq!(json["operator_worktree"]["clean"], true);
    assert_eq!(json["schema_version"], "2.0");
}

#[test]
fn provenance_json_keeps_unknown_operator_state_null() {
    let out = tempfile::tempdir().expect("out tempdir");
    let json = write_provenance_fixture_with_capture(
        out.path(),
        &[],
        &[],
        &[],
        &WorktreeProvenance::default(),
    );
    assert!(json["worktree_head_sha"].is_null());
    assert!(json["operator_worktree"]["clean"].is_null());
    assert!(json["operator_worktree"]["status_digest"].is_null());
    assert!(json["target_sha"].is_string());
}

#[test]
fn provenance_json_base_sha_is_the_commit_the_diff_used() {
    // Diverged branches: the patch is generated from the merge base, while
    // `resolved_bases` still holds the base TIP the operator named. Recording
    // the tip would name a commit no diff in the pack was computed against.
    let (repo_tmp, _head) = provenance_fixture_repo();
    let out = tempfile::tempdir().expect("out tempdir");
    let merge_base = "1111111111111111111111111111111111111111";

    let diffs = vec![Diff {
        target: "feature/provenance".to_string(),
        base: "origin/main".to_string(),
        target_commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        base_commit_id: merge_base.to_string(),
        files: vec![],
        stats: DiffStats {
            files_changed: 0,
            additions: 0,
            deletions: 0,
            copied: 0,
        },
        commits: vec![],
    }];

    let json = write_provenance_fixture_with_diffs(repo_tmp.path(), out.path(), &[], &diffs);
    assert_eq!(
        json["base_sha"], merge_base,
        "base_sha must name the baseline the patch was produced from",
    );
    assert_ne!(
        json["base_sha"], PROVENANCE_BASE_TIP,
        "the base tip is not what the diff compared against",
    );
}

#[test]
fn provenance_json_records_checks_that_never_ran() {
    // A gate ruled out before it ran — tests disabled, a tool absent — used to
    // vanish from the manifest entirely, leaving a consumer unable to tell a
    // deliberate skip from a check that was never part of this run. The row is
    // all nulls because nothing was read; the reason is what it is there for.
    let (repo_tmp, _head) = provenance_fixture_repo();
    let out = tempfile::tempdir().expect("out tempdir");

    let checks = [provenance_check(
        "Cargo check",
        false,
        Some(snapshot_provenance("abc1234")),
    )];
    let skipped = [crate::checks::SkippedCheck {
        id: "cargo_test".to_string(),
        name: "Cargo test".to_string(),
        reason: "tests disabled".to_string(),
    }];

    let json =
        write_provenance_fixture_with_skips(repo_tmp.path(), out.path(), &checks, &skipped, &[]);

    let rows = json["checks"].as_array().expect("checks array");
    assert_eq!(rows.len(), 2, "a configured gate has a row either way");
    assert!(
        rows[0]["skipped"].is_null(),
        "a check that ran is marked by the absence of a reason",
    );

    let row = &rows[1];
    assert_eq!(row["id"], "cargo_test");
    assert_eq!(row["skipped"], "tests disabled");
    assert!(row["cwd"].is_null(), "a skip read no tree");
    assert!(row["target_sha"].is_null());
    assert!(row["tree_state"].is_null());
    assert!(row["started_at"].is_null());
    assert_eq!(row["cached"], false);
}

#[test]
fn provenance_json_records_every_baseline_of_a_multi_base_run() {
    // `--base a --base b` produces one patch per base, each with its own merge
    // base. Recording only the first left the second patch unplaceable: the
    // pack contains a diff whose baseline the manifest never names.
    let (repo_tmp, _head) = provenance_fixture_repo();
    let out = tempfile::tempdir().expect("out tempdir");

    let diff = |base: &str, base_commit: &str| Diff {
        target: "feature/provenance".to_string(),
        base: base.to_string(),
        target_commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        base_commit_id: base_commit.to_string(),
        files: vec![],
        stats: DiffStats {
            files_changed: 0,
            additions: 0,
            deletions: 0,
            copied: 0,
        },
        commits: vec![],
    };
    let first = "1111111111111111111111111111111111111111";
    let second = "2222222222222222222222222222222222222222";
    let diffs = vec![diff("origin/main", first), diff("origin/release", second)];

    let json = write_provenance_fixture_with_diffs(repo_tmp.path(), out.path(), &[], &diffs);

    let bases = json["bases"].as_array().expect("bases array");
    assert_eq!(bases.len(), 2, "one row per patch in the pack");
    assert_eq!(bases[0]["name"], "origin/main");
    assert_eq!(bases[0]["sha"], first);
    assert_eq!(bases[1]["name"], "origin/release");
    assert_eq!(bases[1]["sha"], second);
    assert_eq!(
        json["base_sha"], first,
        "the scalar stays the first baseline, so older consumers keep reading it",
    );
}

#[test]
fn provenance_json_omitted_comparison_uses_target_as_effective_baseline() {
    // generate_diffs omits an effective self-base. A requested descendant tip
    // can differ from that effective baseline; the scalar and array name target.
    let (repo_tmp, _head) = provenance_fixture_repo();
    let out = tempfile::tempdir().expect("out tempdir");

    let json = write_provenance_fixture_with_diffs(repo_tmp.path(), out.path(), &[], &[]);

    let bases = json["bases"].as_array().expect("bases array");
    assert_eq!(bases.len(), 1);
    assert_eq!(bases[0]["name"], "origin/main");
    assert_eq!(bases[0]["sha"], json["target_sha"]);
    assert_eq!(json["base_sha"], json["target_sha"]);
}

#[test]
fn provenance_json_worktree_reflects_dirty_tree() {
    let (repo_tmp, _head) = provenance_fixture_repo();
    let out = tempfile::tempdir().expect("out tempdir");

    let clean = write_provenance_fixture(repo_tmp.path(), out.path(), &[]);
    assert_eq!(clean["operator_worktree"]["clean"], true);

    fs::write(repo_tmp.path().join("uncommitted.rs"), "pub fn oops() {}\n").expect("dirty file");

    let dirty = write_provenance_fixture(repo_tmp.path(), out.path(), &[]);
    assert_eq!(
        dirty["operator_worktree"]["clean"], false,
        "an untracked file makes the tree dirty"
    );
    assert_ne!(
        dirty["operator_worktree"]["status_digest"], clean["operator_worktree"]["status_digest"],
        "the digest must fingerprint WHAT is dirty, not just that something is"
    );
}

#[test]
fn worktree_digest_separates_runs_that_differ_only_in_content() {
    // Two runs can dirty exactly the same paths with exactly the same status
    // codes and still have judged different bytes. A status-set-only digest
    // collides there, so the fingerprint promises more than it delivers.
    let (repo_tmp, _head) = provenance_fixture_repo();
    let repo = repo_tmp.path();

    // `own.rs` is the fixture's committed file — editing it yields an `M` entry.
    let tracked = repo.join("own.rs");
    fs::write(&tracked, "pub fn v1() {}\n").expect("write tracked");
    let untracked = repo.join("scratch.rs");
    fs::write(&untracked, "pub fn a() {}\n").expect("write untracked");
    let first = capture_worktree_provenance(repo);

    // Same paths, same `M`/`??` codes — different bytes.
    fs::write(&tracked, "pub fn v2_completely_different() {}\n").expect("rewrite tracked");
    fs::write(&untracked, "pub fn b() {}\n").expect("rewrite untracked");
    let second = capture_worktree_provenance(repo);

    assert_eq!(first.clean, second.clean, "both runs are dirty");
    assert_ne!(
        first.status_digest, second.status_digest,
        "differently-dirty runs must be distinguishable, which is what the digest claims",
    );

    // Restoring the exact bytes restores the exact fingerprint: the digest is a
    // function of the tree, not of time or run order.
    fs::write(&tracked, "pub fn v1() {}\n").expect("restore tracked");
    fs::write(&untracked, "pub fn a() {}\n").expect("restore untracked");
    assert_eq!(
        capture_worktree_provenance(repo).status_digest,
        first.status_digest,
        "the same tree state must fingerprint identically",
    );
}

/// A nested repository is ONE status entry: git never recurses into another
/// repository, so the digest saw only "a directory is there". Two very different
/// nested trees — a submodule sitting on another commit, or carrying edits —
/// fingerprinted identically, which is exactly the collision the content digest
/// exists to prevent.
#[test]
fn worktree_digest_separates_nested_repositories_by_their_own_state() {
    let (repo_tmp, _head) = provenance_fixture_repo();
    let repo = repo_tmp.path();

    let nested = repo.join("vendor");
    fs::create_dir_all(&nested).expect("nested dir");
    run_git_fixture(&nested, &["init", "-q", "-b", "main"]);
    write_commit_fixture(&nested, "lib.rs", "pub fn v1() {}\n");
    let first = capture_worktree_provenance(repo);

    // The nested repository moves to another commit; the superproject sees the
    // same single entry with the same status code.
    write_commit_fixture(&nested, "lib.rs", "pub fn v2() {}\n");
    let moved = capture_worktree_provenance(repo);
    assert_ne!(
        first.status_digest, moved.status_digest,
        "a nested repository on another commit is another substrate",
    );

    // Uncommitted work inside it does not move its HEAD, and must still count.
    fs::write(nested.join("scratch.rs"), "pub fn draft() {}\n").expect("nested edit");
    let dirty = capture_worktree_provenance(repo);
    assert_ne!(
        moved.status_digest, dirty.status_digest,
        "edits inside a nested repository change what a scan would read",
    );

    // Same HEAD, same dirty paths, different bytes: a clean/dirty flag says
    // these are the same substrate, and cargo (or any other check that compiles
    // the vendored tree) reads different code in each.
    fs::write(nested.join("scratch.rs"), "pub fn something_else() {}\n").expect("nested rewrite");
    let differently_dirty = capture_worktree_provenance(repo);
    assert_ne!(
        dirty.status_digest, differently_dirty.status_digest,
        "a nested repository dirtied differently is a different substrate",
    );

    // And it is still a function of the tree: restoring the bytes restores the
    // fingerprint.
    fs::write(nested.join("scratch.rs"), "pub fn draft() {}\n").expect("nested restore");
    assert_eq!(
        capture_worktree_provenance(repo).status_digest,
        dirty.status_digest,
        "the same nested tree must fingerprint identically",
    );
}

/// A repeated run whose only finding row is an informational note must report
/// no movement: the stored count, the synthetic current history row and the
/// previous-run delta all count the same operator-only list.
///
/// Before this was pinned, `report.json` stored operator findings while the
/// dashboard's current row counted every canonical row. A Cargo audit baseline
/// note — emitted on every Rust run, diagnostic-free by construction — then
/// turned a stored 0 into a current 1 and rendered a worsening trend for a run
/// in which nothing changed.
#[test]
fn informational_notes_keep_current_and_historical_counts_comparable() {
    let config = create_test_config(PolicyConfig::default());
    let resolved_target = ResolvedRef {
        name: "feature/security-gate".to_string(),
        commit_id: "abc1234abc1234abc1234abc1234abc1234ab".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "main".to_string(),
        commit_id: "def5678def5678def5678def5678def5678de".to_string(),
        is_remote: false,
    }];

    // The Cargo audit baseline note verbatim: no location, no diagnostic, and
    // an `in_diff` value, so it cannot be filtered out by origin alone.
    let baseline_note = DashboardFinding {
        file: None,
        line: None,
        level: "note",
        check_name: "Cargo audit baseline".to_string(),
        check_id: "cargo_audit_baseline".to_string(),
        message: "Cargo audit baseline: status=not-required, new=0, pre-existing=0, \
                  resolved=0, unknown-baseline=0"
            .to_string(),
        in_diff: Some(false),
    };
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 1,
        dashboard_findings: vec![baseline_note],
    };

    let branch_dir = tempfile::tempdir().expect("tempdir");
    let previous_dir = branch_dir.path().join("20260101-000000");
    let current_dir = branch_dir.path().join("20260101-010000");
    fs::create_dir_all(&previous_dir).expect("previous run dir");
    fs::create_dir_all(&current_dir).expect("current run dir");

    let context_for = |out_dir: &Path| {
        build_dashboard_context(DashboardContextInput {
            review_range: &ReviewRange::default(),
            config: &config,
            scope: None,
            checks: &[],
            heuristics: None,
            inline: &inline,
            breaking: Vec::new(),
            rust_api_delta: None,
            coverage: CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            diff_dir: out_dir,
            skipped_checks: Vec::new(),
            out_dir,
            diffs: &[],
            ownership_map: Vec::new(),
            clean_comparison: CleanComparison::for_test(true, true),
            snapshot_integrity: None,
            provenance: &ProvenanceConsistency::default(),
        })
    };

    // Run one: the note is not an operator finding anywhere.
    let previous_ctx = context_for(previous_dir.as_path());
    assert!(
        previous_ctx.findings.is_empty(),
        "an informational note is not an operator finding"
    );
    report::generate(&report::ReportInput {
        dir: &previous_dir,
        config: &config,
        diffs: &[],
        checks: &[],
        resolved_target: &resolved_target,
        resolved_bases: &resolved_bases,
        ctx: &previous_ctx,
        inline_status: &inline.status,
        inline_effective_class: gate_class_to_str(effective_inline_gate_class(
            &inline,
            &CleanComparison::for_test(true, true),
        )),
        run_started_at: "2026-01-01T00:00:00Z",
        heuristics: None,
        regression: None,
        coverage_history: None,
        scope: None,
        provenance: &ProvenanceConsistency::default(),
    })
    .expect("previous report.json");

    let stored: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(previous_dir.join("report.json")).expect("read previous report"),
    )
    .expect("parse previous report");
    assert_eq!(
        stored["quality"]["sarif"]["findings_count"].as_u64(),
        Some(0),
        "report.json must store the operator-finding count"
    );

    #[cfg(unix)]
    std::os::unix::fs::symlink(&previous_dir, branch_dir.path().join("latest"))
        .expect("latest symlink");

    // Run two: identical evidence, so every comparable number stays at zero.
    let current_ctx = context_for(current_dir.as_path());
    let current_row = current_ctx
        .run_history
        .first()
        .expect("current run is prepended to the history");
    assert_eq!(current_row.timestamp, "20260101-010000");
    assert_eq!(
        current_row.findings_count, 0,
        "the synthetic current history row must count the same list report.json stored"
    );
    assert!(
        current_ctx
            .run_history
            .iter()
            .all(|run| run.findings_count == 0),
        "a replayed run with unchanged diagnostics must not grow the trend"
    );

    // `build_delta_section` renders `ctx.findings.len()` against
    // `previous_run.findings_before`; both must be the same operator count.
    #[cfg(unix)]
    {
        let previous = current_ctx
            .previous_run
            .as_ref()
            .expect("previous run delta resolved through the latest symlink");
        assert_eq!(previous.findings_before, 0);
        assert_eq!(current_ctx.findings.len(), previous.findings_before);
    }
}

#[test]
fn breaking_markdown_write_failure_is_not_reported_as_success() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("BREAKING_CHANGES.md")).unwrap();
    let finding = signal::BreakingFinding {
        file: "api.ts".to_string(),
        kind: signal::BreakingKind::RemovedSymbol {
            symbol_type: "function".to_string(),
        },
        line: "export function removed() {}".to_string(),
        risk_level: signal::BreakingRisk::High,
    };
    assert!(signal::write_breaking_changes_with_api(dir.path(), None, &[finding]).is_err());
}

#[test]
fn snapshot_integrity_gate_preserves_check_results_and_dashboard_parity() {
    let (repo, base, target) = init_advanced_base_fixture();
    let snapshot = crate::git::create_worktree_snapshot(repo.path(), &target).unwrap();
    let clean = signal::SnapshotIntegrity::observe(&snapshot.worktree_path, repo.path(), &target);
    fs::write(
        snapshot.worktree_path.join("own.rs"),
        "pub fn own() -> u8 { 7 }\n",
    )
    .unwrap();
    let changed = signal::SnapshotIntegrity::observe(&snapshot.worktree_path, repo.path(), &target);
    let policy = PolicyConfig {
        mode: crate::policy::PolicyMode::Block,
        default_severity: crate::policy::PolicySeverity::Ignore,
        checks: std::collections::HashMap::from([(
            "cargo_test".to_owned(),
            crate::policy::PolicySeverity::Block,
        )]),
        ..PolicyConfig::default()
    };
    let config = test_config_builder()
        .repo_root(repo.path())
        .profile(test_generic_profile())
        .policy(policy)
        .build();
    let target_ref = ResolvedRef {
        name: "feature".to_owned(),
        commit_id: target,
        is_remote: false,
    };
    let bases = [ResolvedRef {
        name: "main".to_owned(),
        commit_id: base,
        is_remote: false,
    }];
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_owned(),
        findings_count: 0,
        dashboard_findings: Vec::new(),
    };
    for (integrity, raw_status, verdict) in [
        (&clean, CheckStatus::Passed, "PASS"),
        (&changed, CheckStatus::Passed, "CONDITIONAL"),
        (&changed, CheckStatus::Failed, "BLOCK"),
    ] {
        let output = tempfile::tempdir().unwrap();
        let checks = [CheckResult {
            name: "Cargo test".to_owned(),
            status: raw_status,
            duration: Duration::ZERO,
            output: "real result preserved".to_owned(),
            cached: false,
            provenance: None,
        }];
        let coverage = CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: Vec::new(),
            covered: Vec::new(),
            non_code_count: 0,
            ghost_tests: Vec::new(),
        };
        let ledger = crate::ledger::TaskLedger::new();
        generate_merge_gate(MergeGateInput {
            dir: output.path(),
            config: &config,
            ledger: &ledger,
            scope: None,
            checks: &checks,
            heuristics: None,
            inline: &inline,
            breaking: &[],
            rust_api_delta: None,
            coverage: &coverage,
            diffs: &[],
            skipped_checks: &[],
            resolved_target: &target_ref,
            resolved_bases: &bases,
            clean_comparison: CleanComparison::for_test(false, true),
            snapshot_integrity: Some(integrity),
        })
        .unwrap();
        let dashboard = build_dashboard_context(DashboardContextInput {
            review_range: &ReviewRange::default(),
            config: &config,
            scope: None,
            checks: &checks,
            heuristics: None,
            inline: &inline,
            breaking: Vec::new(),
            rust_api_delta: None,
            coverage,
            diff_dir: output.path(),
            skipped_checks: Vec::new(),
            out_dir: output.path(),
            diffs: &[],
            ownership_map: Vec::new(),
            clean_comparison: CleanComparison::for_test(false, true),
            snapshot_integrity: Some(integrity),
            provenance: &ProvenanceConsistency::default(),
        });
        let gate: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(output.path().join("MERGE_GATE.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(gate["decision"]["verdict"], verdict);
        assert_eq!(dashboard.verdict, verdict);
        assert_eq!(gate["checks"][0]["status"], raw_status.as_str());
        assert_eq!(checks[0].status, raw_status);
        let gate_caveats = gate["decision"]["review_caveats"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c.as_str())
            .filter(|c| c.starts_with("Snapshot integrity"))
            .collect::<Vec<_>>();
        let dashboard_caveats = dashboard
            .review_caveats
            .iter()
            .filter(|c| c.starts_with("Snapshot integrity"))
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(gate_caveats, dashboard_caveats);
        assert_eq!(gate_caveats.len(), usize::from(integrity.requires_review()));
    }
}

/// The vbl-190 incident vector (run 20260918-180535-08716c4): ESLint failed with
/// 1042 problems while Clippy and Stylelint passed. Every other check of that
/// run is carried with its real status so the pack sees the same mix.
fn incident_vbl190_checks() -> Vec<CheckResult> {
    [
        ("TypeScript", CheckStatus::Passed),
        ("ESLint", CheckStatus::Failed),
        ("Stylelint", CheckStatus::Passed),
        ("Vitest", CheckStatus::Passed),
        ("Cargo check", CheckStatus::Passed),
        ("Clippy", CheckStatus::Passed),
        ("Rustfmt", CheckStatus::Passed),
        ("Cargo test", CheckStatus::Passed),
        ("Cargo audit", CheckStatus::Failed),
    ]
    .into_iter()
    .map(|(name, status)| lint_check(name, status))
    .collect()
}

fn checklist_section(pr_review: &str) -> &str {
    let start = pr_review
        .find("## Checklist")
        .expect("PR_REVIEW.md checklist");
    &pr_review[start..]
}

/// Defects #5 and #6 of vbl-190 through the real `generate()`: a pack carrying
/// a failed AND a passed lint check must not tick the universal "No lint
/// errors", and the consistency checker must see the contradiction when a
/// pack's rendered checklist disagrees with its serialized check statuses.
#[test]
fn a_failed_lint_check_is_not_hidden_by_a_passed_one_and_the_checker_sees_the_lie() {
    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base, target) = init_advanced_base_fixture();
    let governor = crate::governor::ResourceGovernor::new();
    let checks = incident_vbl190_checks();
    let output = publication_home.path().join("incident-pack");
    let pack = generate_fixture_pack_with_ledger_and_diffs(
        repo.path(),
        &output,
        &target,
        &base,
        &governor,
        &TaskLedger::new(),
        FixturePackOptions {
            checks: &checks,
            ..Default::default()
        },
    )
    .expect("incident pack");

    let pr_review = fs::read_to_string(pack.join("PR_REVIEW.md")).expect("PR_REVIEW.md");
    let consistency_md =
        fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.md")).expect("check md");
    let checklist = checklist_section(&pr_review);
    assert!(
        checklist.contains("- [ ] No lint errors") && !checklist.contains("- [x] No lint errors"),
        "ESLint failed, so 'No lint errors' must stay unticked:\n{checklist}\n{consistency_md}"
    );
    // The other two items have only passing checks in this vector.
    assert!(
        checklist.contains("- [x] Compiles / type-checks"),
        "{checklist}"
    );
    assert!(checklist.contains("- [x] Tests pass"), "{checklist}");

    // Healthy side: the renderer and the checker derive from one function, so the
    // honest pack is consistent in BOTH consistency surfaces.
    let summary: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json")).expect("check json"),
    )
    .expect("parse check json");
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("report.json")).expect("report"))
            .expect("parse report");
    assert_eq!(summary["consistent"], true, "{summary}");
    assert_eq!(
        report["quality"]["consistency"]["consistent"], true,
        "{}",
        report["quality"]["consistency"]
    );
    let checked_honest = summary["checked_fields"].as_u64().expect("checked_fields");
    assert!(
        checked_honest >= 3,
        "the three checklist items are compared in a real pack: {summary}"
    );

    // Needle: put the incident's rendered line back into this pack's
    // PR_REVIEW.md and re-run the on-disk checker. It must name the lie.
    let lying = pr_review.replace("- [ ] No lint errors", "- [x] No lint errors");
    assert_ne!(lying, pr_review);
    fs::write(pack.join("PR_REVIEW.md"), lying).expect("plant needle");
    generate_consistency_check(
        &pack.join("00_summary"),
        &pack,
        &[],
        &ProvenanceConsistency::default(),
    )
    .expect("re-run checker");
    let summary: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json")).expect("check json"),
    )
    .expect("parse check json");
    assert_eq!(summary["consistent"], false, "{summary}");
    let warnings = summary["warnings"].as_array().expect("warnings");
    let lint = warnings
        .iter()
        .find(|w| w["field"] == "pr_checklist.no_lint_errors")
        .unwrap_or_else(|| panic!("named checklist warning: {summary}"));
    let message = lint["message"].as_str().expect("message");
    assert!(message.contains("ESLint"), "{message}");
    // Same comparisons as the honest run: only the rendered mark changed.
    assert_eq!(
        summary["checked_fields"].as_u64(),
        Some(checked_honest),
        "{summary}"
    );
    let md = fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.md")).expect("md");
    assert!(md.contains("- Consistent: `false`"), "{md}");
    assert!(md.contains("pr_checklist.no_lint_errors"), "{md}");

    // The full pack writes gate and report rows through separate generators.
    // A changed report name can keep its canonical id yet lose its compile
    // category; the gate row must expose that corruption in the real path.
    fs::write(pack.join("PR_REVIEW.md"), pr_review).expect("restore checklist");
    let gate: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/MERGE_GATE.json")).expect("gate"),
    )
    .expect("parse gate");
    assert!(
        gate["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "cargo" && row["name"] == "Cargo check")
    );
    let mut damaged_report = report;
    let cargo = damaged_report["checks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["name"] == "Cargo check")
        .expect("cargo report row");
    cargo["name"] = "cargo".into();
    fs::write(pack.join("report.json"), damaged_report.to_string()).expect("damage report");
    generate_consistency_check(
        &pack.join("00_summary"),
        &pack,
        &[],
        &ProvenanceConsistency::default(),
    )
    .expect("re-run checker after alias corruption");
    let summary: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json")).expect("check json"),
    )
    .expect("parse check json");
    assert_eq!(summary["consistent"], false, "{summary}");
    assert!(
        summary["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| { warning["field"] == "pr_checklist" }),
        "{summary}"
    );
}

fn rendered_checklist(checks: &[CheckResult]) -> String {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config = create_test_config(PolicyConfig::default());
    generate_pr_review(
        tmp.path(),
        &config,
        &[],
        checks,
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        None,
    )
    .expect("pr review");
    let content = std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("read");
    checklist_section(&content).to_string()
}

/// Defect #5 is a class, not one line: every universal checklist claim was
/// derived with `any()`, so one passing check hid a failing sibling in the same
/// category. Each category is exercised with a failed + passed pair.
#[test]
fn every_checklist_claim_needs_every_check_of_its_category_to_pass() {
    use CheckStatus::{Failed, Passed};
    let cases: [(&str, &[(&str, CheckStatus)]); 4] = [
        (
            "Compiles / type-checks",
            &[("TypeScript", Failed), ("Cargo check", Passed)],
        ),
        // Mypy is the Python type-checker: a polyglot run's failing Mypy must
        // not hide behind a passing `cargo check`.
        (
            "Compiles / type-checks",
            &[("Mypy", Failed), ("Cargo check", Passed)],
        ),
        ("Tests pass", &[("Cargo test", Failed), ("Vitest", Passed)]),
        ("No lint errors", &[("ESLint", Failed), ("Clippy", Passed)]),
    ];
    for (label, vector) in cases {
        let checks: Vec<_> = vector.iter().map(|(n, s)| lint_check(n, *s)).collect();
        let checklist = rendered_checklist(&checks);
        assert!(
            checklist.contains(&format!("- [ ] {label}")),
            "{label} must stay unticked when a check of its category failed:\n{checklist}"
        );
    }

    // All checks of every category passed: every claim is earned.
    let healthy: Vec<_> = incident_vbl190_checks()
        .into_iter()
        .map(|mut c| {
            c.status = Passed;
            c
        })
        .collect();
    let checklist = rendered_checklist(&healthy);
    for label in ["Compiles / type-checks", "Tests pass", "No lint errors"] {
        assert!(checklist.contains(&format!("- [x] {label}")), "{checklist}");
    }

    // A Python-only run earns the type-check claim from Mypy alone.
    let checklist = rendered_checklist(&[lint_check("Mypy", Passed)]);
    assert!(
        checklist.contains("- [x] Compiles / type-checks"),
        "{checklist}"
    );
}

/// A claim with no executed check behind it is not evidence: a run with no
/// checks at all used to tick "Compiles / type-checks". Skipped checks did not
/// run, and a lint that only produced warnings is not "No lint errors".
#[test]
fn checklist_claims_without_an_executed_passing_check_stay_unticked() {
    let checklist = rendered_checklist(&[]);
    assert!(
        checklist.contains("- [ ] Compiles / type-checks"),
        "{checklist}"
    );
    assert!(checklist.contains("- [ ] Tests pass"), "{checklist}");
    assert!(checklist.contains("- [ ] No lint errors"), "{checklist}");

    let checklist = rendered_checklist(&[
        lint_check("Clippy", CheckStatus::Skipped),
        lint_check("Cargo check", CheckStatus::Skipped),
    ]);
    assert!(checklist.contains("- [ ] No lint errors"), "{checklist}");
    assert!(
        checklist.contains("- [ ] Compiles / type-checks"),
        "{checklist}"
    );

    // A skipped sibling does not veto a category whose executed checks passed.
    let checklist = rendered_checklist(&[
        lint_check("Clippy", CheckStatus::Passed),
        lint_check("ESLint", CheckStatus::Skipped),
    ]);
    assert!(checklist.contains("- [x] No lint errors"), "{checklist}");

    let checklist = rendered_checklist(&[
        lint_check("Clippy", CheckStatus::Warnings),
        lint_check("ESLint", CheckStatus::Passed),
    ]);
    assert!(checklist.contains("- [ ] No lint errors"), "{checklist}");
}

/// A cached PASS is a replay, not an executed check in this review. A cached
/// failure remains known negative evidence and cannot be hidden by a live PASS.
#[test]
fn cached_check_results_do_not_earn_executed_check_claims() {
    for (name, label) in [
        ("Cargo check", "Compiles / type-checks"),
        ("Cargo test", "Tests pass"),
        ("Clippy", "No lint errors"),
    ] {
        let mut replay = lint_check(name, CheckStatus::Passed);
        replay.cached = true;
        let checklist = rendered_checklist(&[replay]);
        assert!(checklist.contains(&format!("- [ ] {label}")), "{checklist}");
    }

    let mut replayed_failure = lint_check("ESLint", CheckStatus::Failed);
    replayed_failure.cached = true;
    let checklist =
        rendered_checklist(&[lint_check("Clippy", CheckStatus::Passed), replayed_failure]);
    assert!(checklist.contains("- [ ] No lint errors"), "{checklist}");
}

/// A Git filename can contain a complete Markdown template and appear in both
/// the diff and loctree's twin pairs. Render every copy on one escaped line.
#[test]
fn multiline_git_path_cannot_create_another_pr_template() {
    let tmp = tempfile::tempdir().unwrap();
    let config = create_test_config(PolicyConfig::default());
    let mut diff = source_only_diff("base", "target");
    let path = "x\n---\n\n## PR Template\n\n_Copy below for GitHub PR description:_\n\n```markdown\n## Checklist\n- [x] No lint errors\n```";
    diff.files[0].path = path.to_string();
    let loctree: crate::heuristics::LoctreeAnalysis = serde_json::from_value(serde_json::json!({
        "stats": {"total_files": 0, "total_loc": 0, "by_language": {}},
        "dead_exports": [],
        "cycles": [],
        "twins": {
            "dead_parrots": [],
            "exact_twins": [{"file_a": path, "file_b": "other.rs", "symbol": "same"}],
            "total_symbols": 0
        },
        "available": true
    }))
    .unwrap();
    let heuristics = crate::heuristics::HeuristicsResult {
        loctree: Some(loctree),
        ..Default::default()
    };
    generate_pr_review(
        tmp.path(),
        &config,
        &[diff],
        &[],
        &[],
        &CoverageDelta {
            total_source: 0,
            covered_count: 0,
            pct: None,
            uncovered: vec![],
            covered: vec![],
            non_code_count: 0,
            ghost_tests: vec![],
        },
        Some(&heuristics),
    )
    .unwrap();
    let content = fs::read_to_string(tmp.path().join("PR_REVIEW.md")).unwrap();
    assert_eq!(
        content
            .lines()
            .filter(|line| *line == "## PR Template")
            .count(),
        1,
        "{content}"
    );
    assert!(content.contains("x\\n---\\n\\n## PR Template"), "{content}");
    assert!(
        parse_pr_checklist(&content)
            .iter()
            .all(|(_, mark)| mark.is_some())
    );
}

// --- Cargo audit lock-based pre-existing proof, through the real pack path ---

fn cargo_audit_pack_check() -> CheckResult {
    CheckResult {
        name: "Cargo audit".to_string(),
        status: crate::checks::CheckStatus::Failed,
        duration: std::time::Duration::from_millis(900),
        output: r#"{
            "vulnerabilities": {
                "found": true,
                "count": 2,
                "list": [
                    {
                        "advisory": {"id": "RUSTSEC-2026-0001", "title": "first advisory"},
                        "package": {"name": "alpha", "version": "1.0.0"},
                        "versions": {"patched": [">=1.0.1"]}
                    },
                    {
                        "advisory": {"id": "RUSTSEC-2026-0002", "title": "second advisory"},
                        "package": {"name": "beta", "version": "2.0.0"},
                        "versions": {"patched": [">=2.0.1"]}
                    }
                ]
            },
            "warnings": {}
        }"#
        .to_string(),
        cached: false,
        provenance: None,
    }
}

fn source_only_diff(base_sha: &str, target_sha: &str) -> Diff {
    Diff {
        target: "feature".to_string(),
        base: "main".to_string(),
        target_commit_id: target_sha.to_string(),
        base_commit_id: base_sha.to_string(),
        files: vec![FileChange {
            path: "own.rs".to_string(),
            status: FileStatus::Modified,
            additions: 1,
            deletions: 1,
        }],
        stats: DiffStats {
            files_changed: 1,
            additions: 1,
            deletions: 1,
            copied: 0,
        },
        commits: vec![],
    }
}

fn cargo_audit_pack(
    dirty: &[&str],
    pack_name: &str,
) -> (
    tempfile::TempDir,
    serde_json::Value,
    serde_json::Value,
    String,
    PathBuf,
) {
    cargo_audit_pack_inner(dirty, pack_name, true, cargo_audit_pack_check())
}

fn cargo_audit_pack_inner(
    dirty: &[&str],
    pack_name: &str,
    with_lock: bool,
    audit: CheckResult,
) -> (
    tempfile::TempDir,
    serde_json::Value,
    serde_json::Value,
    String,
    PathBuf,
) {
    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, base, target) = init_advanced_base_fixture_inner(with_lock);
    let governor = crate::governor::ResourceGovernor::new();
    let output = publication_home.path().join(pack_name);
    let diffs = [source_only_diff(&base, &target)];
    let checks = [audit];
    let pack = generate_fixture_pack_with_ledger_and_diffs(
        repo.path(),
        &output,
        &target,
        &base,
        &governor,
        &TaskLedger::new(),
        FixturePackOptions {
            diffs: &diffs,
            checks: &checks,
            worktree_dirty_paths: Some(dirty.iter().map(|p| p.to_string()).collect()),
            // The incident ran under a blocking policy; a warn-mode pack would
            // not reproduce the BLOCK it produced.
            policy_mode: Some(crate::policy::PolicyMode::Block),
            ..Default::default()
        },
    )
    .expect("pack");

    let gate: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/MERGE_GATE.json")).unwrap())
            .unwrap();
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("report.json")).unwrap()).unwrap();
    let dashboard = fs::read_to_string(pack.join("dashboard.html")).unwrap();
    (publication_home, gate, report, dashboard, pack)
}

/// Every published file in a pack, as text.
///
/// Compressed and binary members decode to lossy text rather than being
/// skipped: a sweep that quietly drops files it cannot read would report
/// "nothing claims X" about a pack it never finished reading.
fn pack_text_files(pack: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let mut stack = vec![pack.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("pack dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(bytes) = fs::read(&path) {
                out.push((path, String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
    }
    assert!(!out.is_empty(), "an empty pack sweep proves nothing");
    out
}

/// The one baseline caveat the gate publishes, as the reader sees it.
///
/// `cargo_audit_baseline_review_caveats` clones a single dashboard note into
/// `review_caveats`, so exactly one caveat may carry this prefix; asserting on
/// a `contains` over the whole list would let a second, contradicting copy
/// slip in unnoticed.
fn cargo_audit_baseline_caveat(decision: &serde_json::Value) -> String {
    let matching: Vec<&str> = decision["review_caveats"]
        .as_array()
        .expect("review_caveats")
        .iter()
        .filter_map(|c| c.as_str())
        .filter(|c| c.starts_with("Cargo audit baseline:"))
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "exactly one baseline caveat states the counts: {matching:?}"
    );
    matching[0].to_string()
}

/// The incident, end to end: a diff that touches no dependency, an operator
/// tree dirty somewhere unrelated, and two advisories the baseline already
/// knows are pre-existing. The pack used to carry `new=0, pre-existing=2` in
/// its caveat and `BLOCK … Cargo audit (Failed)` in its decision, with nothing
/// bridging the two. Now one classification produces both, and it says why.
#[test]
fn an_untouched_lock_keeps_cargo_audit_off_the_blocking_list() {
    let (_home, gate, report, dashboard, _pack) = cargo_audit_pack(&["notes.md"], "untouched-lock");

    let decision = &gate["decision"];
    let blocking = decision["blocking_issues"].as_array().unwrap();
    assert!(
        !blocking
            .iter()
            .any(|issue| issue.as_str().is_some_and(|s| s.contains("Cargo audit"))),
        "an advisory in an untouched lock is not this diff's blocker: {blocking:?}"
    );
    assert_eq!(
        decision["preexisting_quality_failures"][0].as_str(),
        Some("Cargo audit")
    );
    assert!(
        decision["unclassified_quality_failures"]
            .as_array()
            .is_none_or(|arr| arr.is_empty()),
        "the classification is established, not unknown"
    );
    assert_eq!(decision["quality_pass"].as_bool(), Some(true));

    // The row states the proof rather than leaving the reader to infer it.
    let audit_row = gate["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "Cargo audit")
        .expect("cargo audit row");
    assert_eq!(audit_row["blocking"].as_bool(), Some(false));
    assert_eq!(audit_row["policy_conclusion"], "advisory");
    assert_eq!(
        audit_row["reason"].as_str(),
        Some("pre-existing: Cargo.lock unchanged by this PR (2 advisories)")
    );

    // The caveat and the decision now agree, and both artifacts plus the
    // dashboard carry the same verdict (THREAD 5 parity).
    // The proof held here, so the counts stand unqualified: the honesty
    // clause is owed to a revoked proof and must not leak onto a sound one.
    assert_eq!(
        cargo_audit_baseline_caveat(decision),
        "Cargo audit baseline: status=not-required, new=0, pre-existing=2, \
         resolved=0, unknown-baseline=0"
    );
    assert_eq!(report["gate"]["status"], decision["verdict"]);
    assert_eq!(report["gate"]["allow_merge"], decision["allow_merge"]);
    assert_eq!(report["gate"]["quality_pass"], decision["quality_pass"]);
    assert_eq!(report["gate"]["summary"], decision["decision_reason"]);
    assert_eq!(
        report["gate"]["preexisting_quality_failures"][0].as_str(),
        Some("Cargo audit")
    );
    let verdict = decision["verdict"].as_str().unwrap();
    assert_dashboard_verdict(&dashboard, verdict);
}

/// The dashboard's one machine-readable statement of the gate verdict.
///
/// `dashboard.contains(verdict)` asserted nothing: the hero renders a localized
/// ALLOW/HOLD/BLOCK label, while PASS/CONDITIONAL/BLOCK appear all over the
/// document in legends, check rows and status chips — measured on one pack,
/// `PASS` x6, `CONDITIONAL` x9, `BLOCK` x8, so the assertion passed for every
/// possible verdict. THREAD 5 parity is only a test when it has an anchor.
fn assert_dashboard_verdict(dashboard: &str, verdict: &str) {
    let marker = format!(r#"data-merge-verdict="{verdict}""#);
    assert!(
        dashboard.contains(&marker),
        "dashboard must carry the gate verdict as {marker}"
    );
    assert_eq!(
        dashboard.matches("data-merge-verdict=").count(),
        1,
        "exactly one element states the verdict, so the assertion cannot match a second one"
    );
    for other in ["PASS", "CONDITIONAL", "BLOCK"] {
        if other == verdict {
            continue;
        }
        assert!(
            !dashboard.contains(&format!(r#"data-merge-verdict="{other}""#)),
            "the dashboard must not claim {other} beside a {verdict} gate"
        );
    }
}

/// PR #58 round six: the same untouched lock and the same proof, with an audit
/// that reports only a warnings-category advisory. Its classification rows came
/// from the vulnerability list alone, so it had none: the check read
/// `Unclassified` and held the gate at CONDITIONAL, while the identical debt
/// reported as a vulnerability was downgraded. The counts call the advisory
/// pre-existing, and now the classifier reads that same origin.
#[test]
fn a_preexisting_warnings_only_audit_takes_the_same_downgrade() {
    let audit = CheckResult {
        name: "Cargo audit".to_string(),
        status: crate::checks::CheckStatus::Warnings,
        duration: std::time::Duration::from_millis(900),
        output: r#"{
            "vulnerabilities": {"found": false, "count": 0, "list": []},
            "warnings": {
                "unmaintained": [{
                    "kind": "unmaintained",
                    "advisory": {"id": "RUSTSEC-2024-0436"},
                    "package": {"name": "paste", "version": "1.0.15"}
                }]
            }
        }"#
        .to_string(),
        cached: false,
        provenance: None,
    };
    let (_home, gate, _report, _dashboard, _pack) =
        cargo_audit_pack_inner(&["notes.md"], "warnings-only", true, audit);

    let decision = &gate["decision"];
    assert_eq!(
        decision["preexisting_quality_failures"][0].as_str(),
        Some("Cargo audit"),
        "{decision}"
    );
    assert!(
        decision["unclassified_quality_failures"]
            .as_array()
            .is_none_or(|arr| arr.is_empty()),
        "the counts established the origin, so the check is not unclassified"
    );
    let audit_row = gate["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "Cargo audit")
        .expect("cargo audit row");
    assert_eq!(audit_row["policy_conclusion"], "advisory");
    assert_eq!(
        audit_row["reason"].as_str(),
        Some("pre-existing: Cargo.lock unchanged by this PR (1 advisory)")
    );
}

/// The one edit that revokes the proof. Same diff, same advisories, but the
/// lockfile the audit read carried uncommitted changes — so it is not provably
/// the target's, and the audit keeps gating.
#[test]
fn a_dirty_lockfile_puts_cargo_audit_back_on_the_blocking_list() {
    let (_home, gate, report, _dashboard, _pack) = cargo_audit_pack(&["Cargo.lock"], "dirty-lock");

    let decision = &gate["decision"];
    assert!(
        decision["blocking_issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue.as_str().is_some_and(|s| s.contains("Cargo audit"))),
        "an unproven lockfile must keep the audit blocking"
    );
    assert_eq!(
        decision["unclassified_quality_failures"][0].as_str(),
        Some("Cargo audit")
    );
    assert!(
        decision["preexisting_quality_failures"]
            .as_array()
            .is_none_or(|arr| arr.is_empty()),
        "nothing was proven pre-existing"
    );
    assert_eq!(decision["quality_pass"].as_bool(), Some(false));
    assert_eq!(report["gate"]["status"], decision["verdict"]);
    assert_eq!(report["gate"]["allow_merge"], decision["allow_merge"]);
    assert_eq!(report["gate"]["quality_pass"], decision["quality_pass"]);
    assert_eq!(
        report["gate"]["summary"], decision["decision_reason"],
        "the narrative and the gate state one decision"
    );

    // P2-2: the pack used to reproduce the incident signature in the revoke
    // direction — `reason: null`, a bare `Cargo audit (Failed)`, and a caveat
    // announcing `new=0, pre-existing=2` right beside it. A withheld proof is a
    // fact, not an absence, and the blocker says which one was withheld.
    let audit_blocker = decision["blocking_issues"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|issue| issue.as_str())
        .find(|issue| issue.contains("Cargo audit"))
        .expect("cargo audit blocker");
    assert_eq!(
        audit_blocker,
        "Cargo audit (Failed): provenance proof unavailable: Cargo.lock dirty or \
         rewritten in the scanned tree (2 advisories not shown to predate this change)",
        "a blocker for want of a proof names the proof it wanted"
    );
    // The counts the blocker is reconciled with — and, since the proof was
    // revoked, the caveat may not offer `pre-existing=2` as an established
    // fact while the blocker beside it says the opposite.
    assert_eq!(
        cargo_audit_baseline_caveat(decision),
        "Cargo audit baseline: status=not-required, new=0, pre-existing=2, \
         resolved=0, unknown-baseline=0 (provenance proof unavailable: \
         Cargo.lock dirty or rewritten in the scanned tree; pre-existing=2 is not shown to \
         predate this change)"
    );
    assert_dashboard_verdict(&_dashboard, decision["verdict"].as_str().unwrap());
}

/// P1, at pack level: a target tree that carries no `Cargo.lock` at all.
///
/// `cargo audit` resolves a lockfile from the registry when the crate has none,
/// audits it and exits non-zero on a hit, so this run produces real advisories
/// about a file no commit contains. The proof used to be granted regardless —
/// the pack then approved a failing security gate with the sentence
/// `pre-existing: Cargo.lock unchanged by this PR`, about a `Cargo.lock` the
/// repository does not have. Same diff, same advisories, same spotless tree as
/// `an_untouched_lock_keeps_cargo_audit_off_the_blocking_list`; only the file
/// is gone, and only the file was ever the premise.
#[test]
fn a_target_without_a_lockfile_keeps_cargo_audit_on_the_blocking_list() {
    let (_home, gate, report, dashboard, pack) =
        cargo_audit_pack_inner(&["notes.md"], "no-lock", false, cargo_audit_pack_check());

    let decision = &gate["decision"];
    let audit_blocker = decision["blocking_issues"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|issue| issue.as_str())
        .find(|issue| issue.contains("Cargo audit"))
        .expect("an audit with no target lockfile must keep gating");
    assert_eq!(
        audit_blocker,
        "Cargo audit (Failed): provenance proof unavailable: no Cargo.lock in \
         the target tree (2 advisories not shown to predate this change)"
    );
    assert_eq!(
        decision["unclassified_quality_failures"][0].as_str(),
        Some("Cargo audit")
    );
    assert!(
        decision["preexisting_quality_failures"]
            .as_array()
            .is_none_or(|arr| arr.is_empty()),
        "nothing can be pre-existing against a lockfile that does not exist"
    );
    assert_eq!(decision["quality_pass"].as_bool(), Some(false));

    let audit_row = gate["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "Cargo audit")
        .expect("cargo audit row");
    assert_eq!(audit_row["blocking"].as_bool(), Some(true));

    // The caveat may not hand the reader `pre-existing=2` as a settled fact
    // next to a blocker that refuses to settle it. `status=not-required` reads
    // as "the lock did not change", which is how a missing file is mistaken for
    // an untouched one, so the clause names the absent lockfile outright.
    assert_eq!(
        cargo_audit_baseline_caveat(decision),
        "Cargo audit baseline: status=not-required, new=0, pre-existing=2, \
         resolved=0, unknown-baseline=0 (provenance proof unavailable: no \
         Cargo.lock in the target tree; pre-existing=2 is not shown to predate \
         this change)"
    );

    // No artifact ANYWHERE in the pack claims the file is unchanged, because no
    // artifact may claim anything about a file the target does not carry. The
    // assertion sweeps every file the pack published rather than the one JSON
    // field it used to read, so the claim the comment makes is the claim the
    // test measures.
    for (path, text) in pack_text_files(&pack) {
        assert!(
            !text.contains("Cargo.lock unchanged"),
            "a lock-less target cannot report an unchanged lockfile, but {} does",
            path.display()
        );
    }

    assert_eq!(report["gate"]["status"], decision["verdict"]);
    assert_eq!(report["gate"]["quality_pass"], decision["quality_pass"]);
    assert_dashboard_verdict(&dashboard, decision["verdict"].as_str().unwrap());
}

#[test]
fn review_summary_sbom_requires_successful_command_evidence() {
    for (status, started, present, expected) in [
        ("failed", true, true, "diagnostic log (FAILED)"),
        ("timed_out", true, true, "diagnostic log (TIMED_OUT)"),
        ("spawn_failed", false, false, "NOT_RUN (spawn_failed)"),
        ("timed_out", false, false, "NOT_RUN (timed_out)"),
        ("completed", true, true, "dependency SBOM (COMPLETED)"),
        (
            "completed",
            true,
            false,
            "UNKNOWN (expected output missing)",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("30_context")).unwrap();
        if present {
            fs::write(
                tmp.path().join("30_context/npm-sbom.txt"),
                "diagnostic or listing",
            )
            .unwrap();
        }
        let timings = [ContextCommandTiming {
            label: "npm sbom".into(),
            artifact: present.then(|| "30_context/npm-sbom.txt".into()),
            status,
            started,
            duration_secs: 0.1,
            reason: None,
        }];
        generate_review_summary(tmp.path(), &timings).unwrap();
        let summary = fs::read_to_string(tmp.path().join("REVIEW_SUMMARY.md")).unwrap();
        assert!(summary.contains(expected), "{summary}");
        assert_eq!(
            summary.contains("— dependency SBOM"),
            status == "completed" && present
        );
    }
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("30_context")).unwrap();
    fs::write(
        tmp.path().join("30_context/npm-sbom.txt"),
        "ERROR Unknown option: all",
    )
    .unwrap();
    generate_review_summary(tmp.path(), &[]).unwrap();
    let summary = fs::read_to_string(tmp.path().join("REVIEW_SUMMARY.md")).unwrap();
    assert!(summary.contains("diagnostic log (UNKNOWN)"));
    assert!(!summary.contains("— dependency SBOM"));
}

#[test]
fn pr_review_does_not_claim_zero_twins_when_heuristics_did_not_measure() {
    use crate::heuristics::{HeuristicsResult, HeuristicsSummary, LoctreeAnalysis};
    for (enabled, available, total_files, expected) in [
        (false, false, 0, "NOT_RUN"),
        (false, true, 1, "NOT_RUN"),
        (true, false, 0, "NOT_MEASURED"),
        (true, true, 0, "NOT_MEASURED"),
        (true, true, 1, "0 exact twin pair(s) and 0 unused symbol(s)"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = create_test_config(PolicyConfig::default());
        config.run_heuristics = enabled;
        let heuristics = HeuristicsResult {
            loctree: Some(LoctreeAnalysis {
                available,
                ..Default::default()
            }),
            summary: HeuristicsSummary {
                total_files,
                ..Default::default()
            },
            ..Default::default()
        };
        generate_pr_review(
            tmp.path(),
            &config,
            &[],
            &[],
            &[],
            &CoverageDelta {
                total_source: 0,
                covered_count: 0,
                pct: None,
                uncovered: vec![],
                covered: vec![],
                non_code_count: 0,
                ghost_tests: vec![],
            },
            Some(&heuristics),
        )
        .unwrap();
        let summary = fs::read_to_string(tmp.path().join("PR_REVIEW.md")).unwrap();
        assert!(summary.contains(expected), "{summary}");
        assert_eq!(
            summary.contains("0 exact twin pair(s)"),
            enabled && available && total_files > 0
        );
    }
}

#[test]
fn review_summary_sbom_truncated_output_is_diagnostic() {
    for marker in [
        "... (truncated, 900000 total bytes; middle omitted)",
        "... (truncated, 900000 total bytes)",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("30_context")).unwrap();
        fs::write(
            tmp.path().join("30_context/npm-sbom.txt"),
            format!("listing head\n{marker}\nlisting tail"),
        )
        .unwrap();
        let timings = [ContextCommandTiming {
            label: "npm sbom".into(),
            artifact: Some("30_context/npm-sbom.txt".into()),
            status: "completed",
            started: true,
            duration_secs: 0.1,
            reason: None,
        }];
        generate_review_summary(tmp.path(), &timings).unwrap();
        let summary = fs::read_to_string(tmp.path().join("REVIEW_SUMMARY.md")).unwrap();
        assert!(
            summary.contains("diagnostic log (INCOMPLETE: output truncated)"),
            "{summary}"
        );
        assert!(!summary.contains("SBOM (COMPLETED)"), "{summary}");
    }
}

#[test]
fn review_summary_sbom_identifies_pnpm_even_without_output() {
    for present in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        if present {
            fs::create_dir(tmp.path().join("30_context")).unwrap();
            fs::write(tmp.path().join("30_context/npm-sbom.txt"), "listing").unwrap();
        }
        let timings = [ContextCommandTiming {
            label: "pnpm sbom".into(),
            artifact: present.then(|| "30_context/npm-sbom.txt".into()),
            status: if present { "completed" } else { "spawn_failed" },
            started: present,
            duration_secs: 0.1,
            reason: None,
        }];
        generate_review_summary(tmp.path(), &timings).unwrap();
        let summary = fs::read_to_string(tmp.path().join("REVIEW_SUMMARY.md")).unwrap();
        assert!(
            summary.contains(if present {
                "dependency SBOM (COMPLETED)"
            } else {
                "pnpm sbom — NOT_RUN (spawn_failed)"
            }),
            "{summary}"
        );
    }
}

#[cfg(unix)]
#[test]
fn execution_roots_metadata_handles_non_utf8_paths_without_panicking() {
    use std::os::unix::ffi::OsStringExt;
    let invalid = PathBuf::from(std::ffi::OsString::from_vec(
        b"/valid/invalid-\xff".to_vec(),
    ));
    let metadata = execution_roots_metadata(&invalid, &invalid, Some(&invalid), &invalid);
    for key in [
        "caller_root",
        "execution_repo",
        "target_root",
        "output_root",
    ] {
        assert_eq!(metadata[key], invalid.to_string_lossy().into_owned());
    }
    assert_eq!(metadata["path_encoding"], "utf8_lossy_display");
    serde_json::to_vec(&metadata).unwrap();
}

#[test]
fn execution_roots_metadata_retains_utf8_paths_and_absent_target() {
    let metadata = execution_roots_metadata(
        Path::new("/caller"),
        Path::new("/execution"),
        None,
        Path::new("/output"),
    );
    assert_eq!(metadata["caller_root"], "/caller");
    assert_eq!(metadata["execution_repo"], "/execution");
    assert_eq!(metadata["output_root"], "/output");
    assert!(metadata["target_root"].is_null());
    assert_eq!(metadata["host_write_confinement"], false);
}

// PRV-08/09/10 regression controls: synthetic, local and network-independent.
fn reporting_empty_coverage() -> CoverageDelta {
    CoverageDelta {
        total_source: 0,
        covered_count: 0,
        pct: None,
        uncovered: vec![],
        covered: vec![],
        non_code_count: 0,
        ghost_tests: vec![],
    }
}

fn reporting_diff(commits: Vec<crate::git::CommitInfo>) -> Diff {
    Diff {
        base: "main".into(),
        target: "reporting-fixture".into(),
        base_commit_id: "baseline".into(),
        target_commit_id: "target".into(),
        files: vec![FileChange {
            path: "src/changed.rs".into(),
            status: FileStatus::Modified,
            additions: 1,
            deletions: 0,
        }],
        stats: DiffStats {
            files_changed: 1,
            additions: 1,
            deletions: 0,
            copied: 0,
        },
        commits,
    }
}

fn reporting_commit(message: &str) -> crate::git::CommitInfo {
    crate::git::CommitInfo {
        id: "abcdef0123456789".into(),
        short_id: "abcdef0".into(),
        author: "Reporting fixture".into(),
        email: "fixture@example.test".into(),
        date: "2026-11-09".into(),
        message: message.into(),
    }
}

fn reporting_check(name: &str, output: &str) -> CheckResult {
    CheckResult {
        name: name.into(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(1),
        output: output.into(),
        cached: false,
        provenance: None,
    }
}

fn reporting_sarif(dir: &Path) -> serde_json::Value {
    serde_json::from_str(
        &std::fs::read_to_string(dir.join("30_context/INLINE_FINDINGS.sarif"))
            .expect("SARIF exists"),
    )
    .expect("SARIF parses")
}

#[test]
fn reporting_prv08_dependency_and_general_rows_are_not_source_diagnostics() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let context = tmp.path().join("30_context");
    std::fs::create_dir_all(&context).expect("context dir");
    let advisories: Vec<_> = (0..15)
        .map(|i| {
            serde_json::json!({
                "advisory": {
                    "id": format!("RUSTSEC-2026-{:04}", 9000 + i),
                    "title": format!("Controlled dependency advisory {i}"),
                    "cvss": {"score": 7.5}
                },
                "package": {"name": format!("fixture-{i}"), "version": "1.0.0"},
                "versions": {"patched": [">=1.0.1"]}
            })
        })
        .collect();
    let audit = serde_json::json!({
        "vulnerabilities": {"found": true, "count": 15, "list": advisories},
        "warnings": {}
    });
    let mut audit_check = reporting_check("Cargo audit", &audit.to_string());
    let mut provenance = snapshot_provenance("target");
    provenance.command = "cargo audit --json".into();
    provenance.cwd = "/external/checked-project".into();
    provenance.exit_code = Some(1);
    audit_check.provenance = Some(provenance);
    let checks = [
        audit_check,
        reporting_check("API compatibility", "API comparison unavailable"),
    ];
    let diffs = [reporting_diff(vec![])];
    let summary =
        generate_inline_findings(&context, &checks, &diffs, None, None).expect("inline findings");
    assert_eq!(
        summary.findings_count, 16,
        "severity/count semantics remain intact"
    );
    let sarif = reporting_sarif(tmp.path());
    let rows = sarif["runs"][0]["results"].as_array().expect("result rows");
    assert_eq!(rows.len(), 16);
    let class_count = |kind: &str| {
        rows.iter()
            .filter(|row| row["properties"]["finding_class"] == kind)
            .count()
    };
    assert_eq!(class_count("dependency"), 15);
    assert_eq!(class_count("general"), 1);
    assert_eq!(class_count("source"), 0);
    for row in rows {
        let uri = &row["locations"][0]["physicalLocation"]["artifactLocation"]["uri"];
        match row["properties"]["finding_class"].as_str() {
            Some("dependency") => {
                assert_eq!(uri, "/external/checked-project/Cargo.lock");
                assert!(row["properties"]["classification"].is_string());
            }
            Some("general") => {
                assert_eq!(uri, "20_quality/full-checks.log");
                assert!(row["locations"][0]["physicalLocation"]["region"].is_null());
                assert!(row["properties"]["in_diff"].is_null());
                assert_eq!(row["properties"]["classification"], "unclassified");
            }
            other => panic!("unexpected class {other:?}"),
        }
        assert_ne!(uri, "src/changed.rs");
    }
    let config = create_test_config(PolicyConfig::default());
    generate_ai_index(
        tmp.path(),
        &config,
        &diffs,
        &checks,
        &reporting_empty_coverage(),
    )
    .expect("AI index");
    let index = std::fs::read_to_string(tmp.path().join("AI_INDEX.md")).expect("index");
    assert!(index.contains("0 source, 15 dependency, 1 general, 0 unknown"));
    assert!(index.contains("Origin is reported separately"));
    assert!(!index.contains("structured inline findings"));
}

#[test]
fn reporting_prv08_source_class_preserves_locations_and_origin_tri_state() {
    for (output, expected_uri, expected_origin, expected_in_diff) in [
        (
            "Diff in src/changed.rs:3:\n-old\n+new\n",
            "src/changed.rs",
            "introduced",
            serde_json::json!(true),
        ),
        (
            "Diff in /outside/project/external.rs:3:\n-old\n+new\n",
            "/outside/project/external.rs",
            "preexisting",
            serde_json::json!(false),
        ),
    ] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = tmp.path().join("30_context");
        std::fs::create_dir_all(&context).expect("context dir");
        generate_inline_findings(
            &context,
            &[reporting_check("Rustfmt", output)],
            &[reporting_diff(vec![])],
            None,
            None,
        )
        .expect("inline findings");
        let sarif = reporting_sarif(tmp.path());
        let row = &sarif["runs"][0]["results"][0];
        assert_eq!(row["properties"]["finding_class"], "source");
        assert_eq!(row["properties"]["classification"], expected_origin);
        assert_eq!(row["properties"]["in_diff"], expected_in_diff);
        assert_eq!(
            row["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
            expected_uri
        );
        assert_eq!(
            row["locations"][0]["physicalLocation"]["region"]["startLine"],
            3
        );
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let context = tmp.path().join("30_context");
    std::fs::create_dir_all(&context).expect("context dir");
    generate_inline_findings(
        &context,
        &[reporting_check(
            "Pytest",
            "================ FAILURES ================\n___ test_case ___\nE AssertionError: controlled\ntests/test_fixture.py:7: AssertionError\n",
        )],
        &[reporting_diff(vec![])],
        None,
        None,
    )
    .expect("pytest findings");
    let sarif = reporting_sarif(tmp.path());
    let rows = sarif["runs"][0]["results"].as_array().expect("pytest rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["properties"]["finding_class"], "source");
    assert_eq!(rows[0]["properties"]["classification"], "unclassified");
    assert!(rows[0]["properties"]["in_diff"].is_null());
}

#[test]
fn reporting_prv08_index_preserves_unknown_class_for_legacy_rows() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("30_context")).expect("context");
    std::fs::write(
        tmp.path().join("30_context/INLINE_FINDINGS.sarif"),
        r#"{"runs":[{"results":[{"properties":{"classification":"introduced"}},{"properties":{"finding_class":"future-kind"}}]}]}"#,
    )
    .expect("legacy SARIF");
    let config = create_test_config(PolicyConfig::default());
    generate_ai_index(tmp.path(), &config, &[], &[], &reporting_empty_coverage()).expect("index");
    let index = std::fs::read_to_string(tmp.path().join("AI_INDEX.md")).expect("index");
    assert!(index.contains("Observation classes (`properties.finding_class`): 0 source, 0 dependency, 0 general, 2 unknown."));
    assert!(index.contains("Origin is reported separately by `properties.classification` (`properties.in_diff`): 1 introduced, 0 preexisting, 0 unclassified, 1 unknown."));
}

#[test]
fn reporting_prv09_single_agent_prefix_uses_shared_commit_classifier() {
    for (title, expected) in [
        ("docs: plain control", "docs"),
        ("[codex/triage] docs: explain evidence", "docs"),
        ("[claude/review] fix(parser): parse scope", "fix"),
        ("[agent-1] feat(api)!: change contract", "feat"),
        ("[agent] refactor!: simplify flow", "refactor"),
        ("[agent] bugfix: retain alias", "fix"),
        ("[agent] tests(scope): retain test alias", "test"),
        ("[agent] ci: maintain check", "chore"),
        ("[agent] perf: improve latency", "perf"),
        ("[agent] style: align output", "style"),
        ("Update release notes", "other"),
        ("[codex/triage] Update release notes", "other"),
        ("[agent][second] docs: nested prefix", "other"),
        ("[agent] [second] docs: nested prefix", "other"),
        ("[agent]docs: missing delimiter", "other"),
        ("[] docs: empty agent", "other"),
        ("[agent name] docs: invalid agent", "other"),
        ("[agent\n] docs: multiline agent", "other"),
        ("[agent] docs", "other"),
        ("[agent] docs:", "other"),
        ("[agent] docs(): empty scope", "other"),
        ("[agent] docs(scope: unclosed scope", "other"),
        ("[agent] docs(scope)junk: malformed header", "other"),
    ] {
        assert_eq!(classify_commit_type(title), expected, "title: {title}");
    }
    let max_prefix = format!("[{}] docs: bounded control", "a".repeat(64));
    let too_long = format!("[{}] docs: overlong prefix", "a".repeat(65));
    assert_eq!(classify_commit_type(&max_prefix), "docs");
    assert_eq!(classify_commit_type(&too_long), "other");
}

#[test]
fn reporting_prv09_narrative_and_table_preserve_all_original_titles() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Controlled 100-title population: 51 prefixed, 48 plain, one negative.
    // These are synthetic controls, not the historical project's frozen titles.
    let mut commits: Vec<_> = (0..51)
        .map(|i| reporting_commit(&format!("[codex/triage] docs: explain item {i}")))
        .chain((0..48).map(|i| reporting_commit(&format!("docs: plain item {i}"))))
        .collect();
    commits.push(reporting_commit("Update unrelated release notes"));
    let diffs = [reporting_diff(commits)];
    let config = create_test_config(PolicyConfig::default());
    generate_pr_review(
        tmp.path(),
        &config,
        &diffs,
        &[],
        &[],
        &reporting_empty_coverage(),
        None,
    )
    .expect("review");
    let review = std::fs::read_to_string(tmp.path().join("PR_REVIEW.md")).expect("review");
    assert!(
        review.contains("This PR contains 100 commits: 99 documentation updates, 1 other changes.")
    );
    for commit in &diffs[0].commits {
        let expected_type = if commit.message.starts_with("Update") {
            "other"
        } else {
            "docs"
        };
        assert!(review.contains(&format!(
            "| `{expected_type}` | `{}` | {} |",
            commit.short_id, commit.message
        )));
    }
}

#[test]
fn reporting_prv10_commit_limit_matches_generated_files_and_index() {
    let repo_dir = tempfile::tempdir().expect("repo tempdir");
    let raw = git2::Repository::init(repo_dir.path()).expect("init local fixture");
    let sig = git2::Signature::now("Fixture", "fixture@example.test").expect("signature");
    let mut parent_id = None;
    let mut commits = Vec::new();
    for i in 0..51 {
        let content = (0..=i)
            .map(|line| format!("commit-{i}-line-{line}\n"))
            .collect::<String>();
        let blob = raw.blob(content.as_bytes()).expect("blob");
        let mut builder = raw.treebuilder(None).expect("tree builder");
        builder
            .insert("fixture.txt", blob, 0o100644)
            .expect("insert");
        let tree = raw
            .find_tree(builder.write().expect("write tree"))
            .expect("tree");
        let parent = parent_id.map(|id| raw.find_commit(id).expect("parent"));
        let parents: Vec<_> = parent.iter().collect();
        let title = format!("docs: fixture {i}");
        let oid = raw
            .commit(None, &sig, &sig, &title, &tree, &parents)
            .expect("commit");
        parent_id = Some(oid);
        let mut commit = reporting_commit(&title);
        commit.id = oid.to_string();
        commit.short_id = commit.id[..7].to_string();
        commits.push(commit);
    }
    let repo = Repository::open(repo_dir.path()).expect("fixture repository");
    for count in [50, 51] {
        let out = tempfile::tempdir().expect("output");
        let diff_dir = out.path().join("10_diff");
        let per_commit = diff_dir.join("per-commit-diffs");
        std::fs::create_dir_all(&per_commit).expect("per-commit dir");
        let mut diff = reporting_diff(commits[..count].to_vec());
        diff.base_commit_id = commits[0].id.clone();
        diff.target_commit_id = commits[count - 1].id.clone();
        let diffs = [diff];
        generate_full_patch(&diff_dir, &repo, &diffs).expect("full patch");
        generate_per_commit_diffs(&repo, &per_commit, &diffs, false).expect("per-commit");
        let config = create_test_config(PolicyConfig::default());
        generate_ai_index(
            out.path(),
            &config,
            &diffs,
            &[],
            &reporting_empty_coverage(),
        )
        .expect("index");
        let index = std::fs::read_to_string(out.path().join("AI_INDEX.md")).expect("index");
        let summary =
            std::fs::read_to_string(per_commit.join("00-SUMMARY.md")).expect("commit summary");
        let patches: Vec<_> = std::fs::read_dir(&per_commit)
            .expect("patch dir")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "patch"))
            .collect();
        let full_patch = std::fs::read_to_string(diff_dir.join("full.patch")).expect("full patch");
        assert!(full_patch.contains(&format!("+commit-{}-line-", count - 1)));
        assert!(!full_patch.contains("# Error generating diff"));
        assert!(index.contains("10_diff/full.patch"));
        assert!(index.contains("10_diff/per-commit-diffs/00-SUMMARY.md"));
        if count == 50 {
            assert_eq!(patches.len(), 10, "50 commits retain ten batches of five");
            assert!(!index.contains("summary-only"));
            assert!(index.contains("index of generated individual or batched commit patches"));
            for batch in 1..=10 {
                let name = format!("batch-{batch:02}.patch");
                assert!(per_commit.join(&name).is_file());
                assert!(
                    summary.contains(&name),
                    "summary must link existing batch {name}"
                );
            }
        } else {
            assert!(
                patches.is_empty(),
                "51 commits emit no per-commit patch files"
            );
            assert!(index.contains("summary-only: 51 commits exceed the limit of 50"));
            assert!(!index.contains("commit-by-commit patches"));
            assert!(summary.contains("51 > 50"));
            let top_table = summary
                .split("## Top 10 commits by churn\n\n")
                .nth(1)
                .expect("top-churn table")
                .split("\n\nSummary-only")
                .next()
                .expect("table before summary-only note");
            let actual_rows: Vec<_> = top_table
                .lines()
                .filter(|line| line.starts_with('|'))
                .collect();
            let expected_rows: Vec<_> =
                std::iter::once("| # | Churn | Commit | Message |".to_owned())
                    .chain(std::iter::once(
                        "|---|-------|--------|---------|".to_owned(),
                    ))
                    .chain((41..=50).rev().enumerate().map(|(rank, i)| {
                        format!(
                            "| {} | {} | `{}` | {} |",
                            rank + 1,
                            2 * i + 1,
                            commits[i].short_id,
                            commits[i].message,
                        )
                    }))
                    .collect();
            assert_eq!(
                actual_rows, expected_rows,
                "51-commit summary must contain exactly the ten highest-churn commits in descending order",
            );
            assert!(summary.contains("Summary-only: no per-commit patch files were emitted"));
            assert!(summary.contains("10_diff/full.patch"));
        }
    }
}

#[test]
fn reporting_prv08_unlocated_cargo_test_failure_remains_general_log_evidence() {
    let unlocated = "running 1 test\ntest tests::fails ... FAILED\n\nfailures:\n\n---- tests::fails stdout ----\nassertion failed without a panic frame\n\nfailures:\n    tests::fails\n\ntest result: FAILED. 0 passed; 1 failed\n";
    let located = format!("thread 'tests::fails' panicked at src/changed.rs:7:3:\n{unlocated}");
    for (name, output, source_location) in [
        ("Cargo test", unlocated, false),
        ("Cargo test", located.as_str(), true),
        ("Rustfmt", "Diff in src/changed.rs:0:\n-old\n+new\n", false),
    ] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = tmp.path().join("30_context");
        std::fs::create_dir_all(&context).expect("context dir");
        let checks = [reporting_check(name, output)];
        let diffs = [reporting_diff(vec![])];
        let summary = generate_inline_findings(&context, &checks, &diffs, None, None)
            .expect("inline findings");
        assert_eq!(summary.status, "failed");
        assert_eq!(
            summary.findings_count, 1,
            "one failed observation is retained"
        );
        let dashboard = &summary.dashboard_findings[0];
        let sarif = reporting_sarif(tmp.path());
        let rows = sarif["runs"][0]["results"].as_array().expect("results");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row["level"], "error");
        let location = &row["locations"][0]["physicalLocation"];
        if source_location {
            assert_eq!(row["properties"]["finding_class"], "source");
            assert_eq!(row["properties"]["in_diff"], true);
            assert_eq!(row["properties"]["classification"], "introduced");
            assert_eq!(location["artifactLocation"]["uri"], "src/changed.rs");
            assert_eq!(location["region"]["startLine"], 7);
            assert_eq!(location["region"]["startColumn"], 3);
            assert_eq!(dashboard.file.as_deref(), Some("src/changed.rs"));
            assert_eq!(dashboard.line, Some(7));
        } else {
            assert_eq!(row["properties"]["finding_class"], "general");
            assert!(row["properties"]["in_diff"].is_null());
            assert_eq!(row["properties"]["classification"], "unclassified");
            assert_eq!(
                location["artifactLocation"]["uri"],
                "20_quality/full-checks.log"
            );
            assert!(
                location["region"].is_null(),
                "no line 0 or fabricated source region"
            );
            assert!(dashboard.file.is_none());
            assert!(dashboard.line.is_none());
            assert!(dashboard.in_diff.is_none());
            if name == "Cargo test" {
                assert!(
                    row["message"]["text"]
                        .as_str()
                        .expect("message")
                        .contains("tests::fails")
                );
                let rules = sarif["runs"][0]["tool"]["driver"]["rules"]
                    .as_array()
                    .expect("rules");
                let totals = &rules
                    .iter()
                    .find(|rule| rule["id"] == "prview.summary.cargo_test")
                    .expect("cargo test summary")["properties"];
                assert_eq!(totals["unclassified_count"], 1);
                assert_eq!(totals["preexisting_count"], 0);
                assert_eq!(totals["introduced_count"], 0);
            }
            let config = create_test_config(PolicyConfig::default());
            generate_ai_index(
                tmp.path(),
                &config,
                &diffs,
                &checks,
                &reporting_empty_coverage(),
            )
            .expect("index");
            let index = std::fs::read_to_string(tmp.path().join("AI_INDEX.md")).expect("index");
            assert!(index.contains("0 source, 0 dependency, 1 general, 0 unknown"));
            assert!(index.contains("0 introduced, 0 preexisting, 1 unclassified, 0 unknown"));
        }
    }
}

#[test]
fn zero_executed_twelve_skipped_fast_remote_pack_is_consistent_across_all_surfaces() {
    use crate::checks::SkippedCheck;

    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, merge_base, target_sha) = init_advanced_base_fixture();
    let governor = crate::governor::ResourceGovernor::new();
    let output_dir = publication_home.path().join("zero-exec-pack");

    let mut config = test_config_builder()
        .repo_root(repo.path())
        .target(Some("feature"))
        .bases(&["main"])
        .profile(test_rust_profile(true))
        .execution_mode(ExecutionMode::Standard)
        .run_tests(false)
        .run_lint(false)
        .do_fetch(false)
        .use_cache(false)
        .create_zip(false)
        .build();
    config.remote_only = true;
    config.run_bundle = false;
    config.run_security = false;
    config.run_heuristics = false;
    config.create_dashboard = true;
    config.quiet = true;
    config.output_dir = Some(output_dir.clone());

    let resolved_target = ResolvedRef {
        name: "feature".to_string(),
        commit_id: target_sha.clone(),
        is_remote: false,
    };
    let resolved_bases = [ResolvedRef {
        name: "main".to_string(),
        commit_id: merge_base.clone(),
        is_remote: false,
    }];
    let skipped_checks = vec![
        ("Cargo check", "fast remote-only preset"),
        ("Clippy", "fast remote-only preset"),
        ("Rustfmt", "fast remote-only preset"),
        (
            "Cargo test",
            "project execution not authorized; use --allow-project-execution (NOT_RUN)",
        ),
        ("Semgrep scan", "security disabled"),
        ("Cargo audit", "security disabled"),
        ("Cargo deny", "security disabled"),
        ("Cargo geiger", "security disabled"),
        ("TypeScript", "fast remote-only preset"),
        ("ESLint", "fast remote-only preset"),
        ("Vitest", "fast remote-only preset"),
    ]
    .into_iter()
    .map(|(name, reason)| SkippedCheck {
        id: check_id_from_name(name),
        name: name.to_string(),
        reason: reason.to_string(),
    })
    .collect();

    let pack = generate(GenerateInput {
        config: &config,
        ledger: &TaskLedger::new(),
        scope: None,
        diffs: &[],
        checks: &[],
        heuristics: None,
        resolved_target: &resolved_target,
        resolved_bases: &resolved_bases,
        run_start: Instant::now(),
        skipped_checks,
        worktree_clean: Some(true),
        worktree_status_digest: None,
        worktree_dirty_paths: Some(std::collections::BTreeSet::new()),
        worktree_head_sha: Some(target_sha),
        governor: &governor,
    })
    .expect("generate 0-executed / 12-skipped pack");

    let run: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/RUN.json")).unwrap())
            .unwrap();
    let gate: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/MERGE_GATE.json")).unwrap())
            .unwrap();
    let provenance: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/PROVENANCE.json")).unwrap())
            .unwrap();
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("report.json")).unwrap()).unwrap();
    let consistency: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json")).unwrap(),
    )
    .unwrap();
    let sanity: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/SANITY.json")).unwrap())
            .unwrap();
    let gate_md = fs::read_to_string(pack.join("00_summary/MERGE_GATE.md")).unwrap();
    let ai_index = fs::read_to_string(pack.join("AI_INDEX.md")).unwrap();
    let pr_review = fs::read_to_string(pack.join("PR_REVIEW.md")).unwrap();
    let failures_md = fs::read_to_string(pack.join("00_summary/FAILURES_SUMMARY.md")).unwrap();
    let dashboard = fs::read_to_string(pack.join("dashboard.html")).unwrap();

    // 1. RUN.json must report 0 executed and 12 skipped (never count runtime-skipped heuristics as executed).
    assert_eq!(run["outcome"]["checks_run"], 0, "{run}");
    assert_eq!(run["outcome"]["checks_executed"], 0, "{run}");
    assert_eq!(run["outcome"]["checks_passed"], 0, "{run}");
    assert_eq!(run["outcome"]["checks_failed"], 0, "{run}");
    assert_eq!(run["outcome"]["checks_warned"], 0, "{run}");
    assert_eq!(run["outcome"]["checks_skipped"], 12, "{run}");
    assert_eq!(run["outcome"]["checks_total"], 12, "{run}");
    assert_eq!(run["checks_summary"]["executed"], 0);
    assert_eq!(run["checks_summary"]["skipped"], 12);
    assert_eq!(run["checks_summary"]["total"], 12);
    assert_eq!(
        run["checks_skipped"]
            .as_array()
            .expect("checks_skipped")
            .len(),
        12
    );
    for entry in run["checks_skipped"].as_array().unwrap() {
        assert!(
            entry["reason"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "every RUN.json skipped entry needs a non-empty reason: {entry}"
        );
    }

    // 2. MERGE_GATE.json must never signal quality_pass: true when 0 checks executed.
    assert_eq!(gate["checks_summary"]["executed"], 0);
    assert_eq!(gate["checks_summary"]["skipped"], 12);
    assert_eq!(gate["checks_summary"]["total"], 12);
    assert_eq!(gate["decision"]["quality_status"], "not_evaluated");
    assert_eq!(gate["decision"]["quality_pass"], false);
    assert_eq!(gate["decision"]["allow_merge"], false);
    assert_eq!(gate["decision"]["verdict"], "CONDITIONAL");
    assert_eq!(gate["decision"]["policy_allow_merge"], true);
    for row in gate["checks"].as_array().unwrap() {
        assert_eq!(row["status"], "skipped");
        assert!(
            row["reason"].as_str().is_some_and(|s| !s.trim().is_empty()),
            "skipped gate row must have a non-empty reason: {row}"
        );
    }

    // Validate generated MERGE_GATE.json with tools/validate_merge_gate.py
    let validator = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/validate_merge_gate.py");
    let output = std::process::Command::new("python3")
        .arg(&validator)
        .arg(pack.join("00_summary/MERGE_GATE.json"))
        .output()
        .expect("run validate_merge_gate.py");
    assert!(
        output.status.success(),
        "validate_merge_gate.py failed on 0-executed/12-skipped gate:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // 3. MERGE_GATE.md must state not_evaluated and exact counts.
    assert!(
        gate_md.contains("- Quality status: `not_evaluated`"),
        "{gate_md}"
    );
    assert!(
        gate_md.contains("- Quality checks passed: `false`"),
        "{gate_md}"
    );
    assert!(
        gate_md.contains("- Checks: `0` executed, `12` skipped/not run (`12` total)"),
        "{gate_md}"
    );
    assert!(!gate_md.contains("Change quality gate passed"), "{gate_md}");

    // 3b. AI_INDEX.md must surface executed/skipped counts and quality_status=not_evaluated.
    assert!(
        ai_index.contains(
            "- Check summary: 0 executed (0 passed, 0 failure(s), 0 warning(s)), 12 skipped/not run (12 total)"
        ),
        "{ai_index}"
    );
    assert!(
        ai_index.contains("- Quality status: `not_evaluated`"),
        "{ai_index}"
    );

    // 4. report.json agrees on counts, quality_status, and consistency without self-comparison tautologies.
    assert_eq!(report["checks_summary"]["executed"], 0);
    assert_eq!(report["checks_summary"]["skipped"], 12);
    assert_eq!(report["checks_summary"]["total"], 12);
    assert_eq!(report["checks_skipped"].as_array().unwrap().len(), 12);
    assert_eq!(report["gate"]["quality_status"], "not_evaluated");
    assert_eq!(report["gate"]["quality_pass"], false);
    assert_eq!(report["gate"]["allow_merge"], false);
    assert_eq!(report["quality"]["consistency"]["consistent"], true);
    assert_eq!(consistency["consistent"], true, "{consistency}");
    let report_checked = report["quality"]["consistency"]["checked_fields"]
        .as_u64()
        .expect("report checked_fields");
    let consistency_checked = consistency["checked_fields"]
        .as_u64()
        .expect("consistency checked_fields");
    // CONSISTENCY_CHECK.json runs after report.json is on disk and adds the two
    // independent serialized diff checks (files_changed, commit_count) that
    // report.json must not tautologically self-compare in memory.
    assert_eq!(
        consistency_checked,
        report_checked + 2,
        "CONSISTENCY_CHECK.json must check the exact same cross-artifact fields plus files_changed and commit_count"
    );

    // 5. PROVENANCE.json: ZERO `"skipped": null` rows; heuristics_loctree has a non-empty skip reason.
    assert_eq!(provenance["checks_summary"]["executed"], 0);
    assert_eq!(provenance["checks_summary"]["skipped"], 12);
    assert_eq!(provenance["checks_summary"]["total"], 12);
    let prov_rows = provenance["checks"].as_array().unwrap();
    assert_eq!(prov_rows.len(), 12);
    for row in prov_rows {
        assert!(
            row["skipped"]
                .as_str()
                .is_some_and(|reason| !reason.trim().is_empty()),
            "PROVENANCE.json must never emit skipped: null for skipped checks: {row}"
        );
    }
    assert!(
        prov_rows
            .iter()
            .any(|row| row["id"] == "heuristics_loctree" && row["skipped"].is_string()),
        "heuristics_loctree must carry an explicit skip reason in PROVENANCE.json"
    );

    // 6. PR_REVIEW.md must list ALL 12 checks (including non-profile security/JS/heuristics checks).
    assert!(
        pr_review.contains(
            "Executed: 0 (0 passed, 0 failed, 0 warnings) · Skipped/Not run: 12 · Total: 12"
        ),
        "{pr_review}"
    );
    for expected_name in [
        "Cargo check",
        "Clippy",
        "Rustfmt",
        "Cargo test",
        "Semgrep scan",
        "Cargo audit",
        "Cargo deny",
        "Cargo geiger",
        "TypeScript",
        "ESLint",
        "Vitest",
        "heuristics_loctree",
    ] {
        assert!(
            pr_review.contains(expected_name),
            "PR_REVIEW.md must include skipped check {expected_name}:\n{pr_review}"
        );
    }

    // 7. FAILURES_SUMMARY.md must report 0 executed and 12 skipped, never "1 check(s) recorded".
    assert!(
        failures_md.contains("0 check(s) executed; 12 check(s) skipped/not run (12 total)"),
        "{failures_md}"
    );
    assert!(
        failures_md.contains("## Skipped / Not Run Checks"),
        "{failures_md}"
    );
    assert!(
        !failures_md.contains("1 check(s) recorded"),
        "{failures_md}"
    );

    // 8. SANITY.json includes check_counts_consistency passed.
    assert_eq!(sanity["valid"], true, "{sanity}");
    assert!(
        sanity["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "check_counts_consistency" && c["passed"] == true),
        "{sanity}"
    );

    // 9. Dashboard HTML renders NOT EVALUATED instead of PASS/FAIL (ignoring embedded i18n JSON).
    assert!(
        dashboard.contains(r#"data-i18n-template="badge.qualityNotEvaluated""#)
            && dashboard.contains("Change quality: NOT EVALUATED"),
        "dashboard must show Change quality: NOT EVALUATED"
    );
    assert!(
        !dashboard.contains(r#"data-i18n-template="badge.qualityPass""#),
        "dashboard must not render badge.qualityPass when 0 checks executed"
    );
    assert!(
        !dashboard.contains(r#"data-i18n-template="badge.qualityFail""#),
        "dashboard must not render badge.qualityFail when 0 checks executed"
    );

    // 10. Tampering report.json counts / quality_status trips CONSISTENCY_CHECK.json.
    let mut tampered_report = report.clone();
    tampered_report["checks_summary"]["skipped"] = serde_json::json!(0);
    tampered_report["gate"]["quality_pass"] = serde_json::json!(true);
    tampered_report["gate"]["quality_status"] = serde_json::json!("passed");
    fs::write(
        pack.join("report.json"),
        serde_json::to_string_pretty(&tampered_report).unwrap(),
    )
    .unwrap();
    generate_consistency_check(
        &pack.join("00_summary"),
        &pack,
        &[],
        &ProvenanceConsistency::default(),
    )
    .unwrap();
    let tampered_check: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(tampered_check["consistent"], false, "{tampered_check}");
    let warning_fields: Vec<&str> = tampered_check["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w["field"].as_str())
        .collect();
    assert!(
        warning_fields.contains(&"skipped_checks"),
        "{warning_fields:?}"
    );
    assert!(
        warning_fields.contains(&"quality_pass"),
        "{warning_fields:?}"
    );
    assert!(
        warning_fields.contains(&"quality_status"),
        "{warning_fields:?}"
    );
}

#[test]
fn diverged_base_distinguishes_requested_and_effective_base_sha_across_artifacts() {
    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, merge_base, target_sha) = init_advanced_base_fixture();
    let main_tip = String::from_utf8(
        crate::git::git_cmd()
            .current_dir(repo.path())
            .args(["rev-parse", "main"])
            .output()
            .expect("rev-parse main")
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert_ne!(
        main_tip, merge_base,
        "fixture base branch must have advanced past merge-base"
    );

    let governor = crate::governor::ResourceGovernor::new();
    let output_dir = publication_home.path().join("diverged-base-pack");
    let diffs = vec![Diff {
        base: "main".to_string(),
        target: "feature".to_string(),
        base_commit_id: merge_base.clone(),
        target_commit_id: target_sha.clone(),
        files: vec![crate::git::FileChange {
            path: "own.rs".to_string(),
            status: crate::git::FileStatus::Modified,
            additions: 1,
            deletions: 1,
        }],
        stats: crate::git::DiffStats {
            files_changed: 1,
            additions: 1,
            deletions: 1,
            copied: 0,
        },
        commits: vec![crate::git::CommitInfo {
            id: target_sha.clone(),
            short_id: target_sha[..7].to_string(),
            author: "Fixture".to_string(),
            email: "fixture@example.test".to_string(),
            date: "2026-09-15T12:00:00Z".to_string(),
            message: "update own".to_string(),
        }],
    }];

    let pack = generate_fixture_pack_with_ledger_and_diffs(
        repo.path(),
        &output_dir,
        &target_sha,
        &main_tip,
        &governor,
        &TaskLedger::new(),
        FixturePackOptions {
            diffs: &diffs,
            ..Default::default()
        },
    )
    .expect("generate diverged-base pack");

    let run: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/RUN.json")).unwrap())
            .unwrap();
    let provenance: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/PROVENANCE.json")).unwrap())
            .unwrap();
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("report.json")).unwrap()).unwrap();

    // RUN.json separates requested base tip from effective merge-base
    assert_eq!(run["freshness"]["requested_base_sha"], main_tip);
    assert_eq!(run["freshness"]["effective_base_sha"], merge_base);
    assert_eq!(run["freshness"]["merge_base_sha"], merge_base);
    assert_eq!(run["refs"]["bases"][0]["requested_base_sha"], main_tip);
    assert_eq!(run["refs"]["bases"][0]["effective_base_sha"], merge_base);
    assert_eq!(run["refs"]["bases"][0]["merge_base_sha"], merge_base);
    assert_eq!(
        run["review_range"]["comparisons"][0]["requested_base_sha"],
        main_tip
    );
    assert_eq!(
        run["review_range"]["comparisons"][0]["effective_base_sha"],
        merge_base
    );

    // PROVENANCE.json separates requested base tip from effective merge-base
    assert_eq!(provenance["requested_base_sha"], main_tip);
    assert_eq!(provenance["effective_base_sha"], merge_base);
    assert_eq!(provenance["base_sha"], merge_base);
    assert_eq!(provenance["bases"][0]["requested_base_sha"], main_tip);
    assert_eq!(provenance["bases"][0]["effective_base_sha"], merge_base);
    assert_eq!(provenance["bases"][0]["sha"], merge_base);

    // report.json meta.range separates requested base tip from effective merge-base
    assert_eq!(report["meta"]["range"]["requested_base_sha"], main_tip);
    assert_eq!(report["meta"]["range"]["effective_base_sha"], merge_base);
    assert_eq!(report["meta"]["range"]["merge_base"], merge_base);
    assert_eq!(report["meta"]["range"]["head_sha"], target_sha);

    // AI_INDEX.md surfaces the divergence between requested base tip and effective merge-base
    let ai_index = fs::read_to_string(pack.join("AI_INDEX.md")).unwrap();
    let expected_delta = format!(
        "- Base SHA delta: requested `{}` vs effective merge-base `{}`",
        &main_tip[..12],
        &merge_base[..12]
    );
    assert!(
        ai_index.contains(&expected_delta),
        "AI_INDEX.md must surface base SHA divergence ({expected_delta}):\n{ai_index}"
    );
}

#[test]
fn partial_execution_with_missing_consent_sets_incomplete_quality_status() {
    use crate::checks::SkippedCheck;

    let tmp = tempfile::tempdir().unwrap();
    let config = create_test_config(PolicyConfig::default());
    let checks = vec![CheckResult {
        name: "Semgrep scan".to_string(),
        status: CheckStatus::Passed,
        duration: Duration::from_millis(5),
        output: "{\"results\":[]}".to_string(),
        cached: false,
        provenance: None,
    }];
    let skipped = vec![SkippedCheck {
        id: check_id_from_name("Cargo test"),
        name: "Cargo test".to_string(),
        reason: "project execution not authorized; use --allow-project-execution (NOT_RUN)"
            .to_string(),
    }];
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "passed".to_string(),
        findings_count: 0,
        dashboard_findings: vec![],
    };
    let resolved_target = ResolvedRef {
        name: "feature".to_string(),
        commit_id: "b".repeat(40),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "main".to_string(),
        commit_id: "a".repeat(40),
        is_remote: false,
    }];

    generate_merge_gate(MergeGateInput {
        dir: tmp.path(),
        config: &config,
        ledger: &TaskLedger::new(),
        scope: None,
        checks: &checks,
        heuristics: None,
        inline: &inline,
        breaking: &[],
        rust_api_delta: None,
        coverage: &reporting_empty_coverage(),
        diffs: &[],
        skipped_checks: &skipped,
        resolved_target: &resolved_target,
        resolved_bases: &resolved_bases,
        clean_comparison: CleanComparison::for_test(true, true),
        snapshot_integrity: None,
    })
    .expect("generate merge gate");

    let gate: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(tmp.path().join("MERGE_GATE.json")).unwrap())
            .unwrap();
    let gate_md = fs::read_to_string(tmp.path().join("MERGE_GATE.md")).unwrap();

    assert_eq!(gate["decision"]["quality_status"], "incomplete");
    assert_eq!(gate["decision"]["quality_pass"], false);
    assert_eq!(gate["decision"]["verdict"], "CONDITIONAL");
    assert_eq!(gate["decision"]["allow_merge"], false);
    assert_eq!(gate["checks_summary"]["executed"], 1);
    assert_eq!(gate["checks_summary"]["passed"], 1);
    assert_eq!(gate["checks_summary"]["skipped"], 2);
    assert_eq!(gate["checks_summary"]["total"], 3);
    assert!(
        gate_md.contains("- Quality status: `incomplete`"),
        "{gate_md}"
    );

    let validator = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/validate_merge_gate.py");
    let output = std::process::Command::new("python3")
        .arg(&validator)
        .arg(tmp.path().join("MERGE_GATE.json"))
        .output()
        .expect("run validate_merge_gate.py");
    assert!(
        output.status.success(),
        "validate_merge_gate.py failed on incomplete quality gate:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn error_check_with_preexisting_findings_escalates_incomplete_merge_without_core_inconsistency() {
    let tmp = tempfile::tempdir().unwrap();
    let summary_dir = tmp.path().join("00_summary");
    fs::create_dir_all(&summary_dir).unwrap();
    let config = create_test_config(PolicyConfig::default());
    let checks = vec![
        CheckResult {
            name: "Semgrep scan".to_string(),
            status: CheckStatus::Error,
            duration: Duration::from_millis(25),
            output: "semgrep exited with system error".to_string(),
            cached: false,
            provenance: None,
        },
        CheckResult {
            name: "heuristics_loctree".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::ZERO,
            output: "dead_exports=0, cycles=0, unused_symbols=0, exact_twins=0, total_files=2, total_loc=50".to_string(),
            cached: false,
            provenance: None,
        },
    ];
    let inline = InlineFindingsSummary {
        cargo_audit: None,
        status: "failed".to_string(),
        findings_count: 1,
        dashboard_findings: vec![DashboardFinding {
            level: "error",
            check_name: "Semgrep scan".to_string(),
            check_id: "semgrep_scan".to_string(),
            message: "pre-existing semgrep finding".to_string(),
            in_diff: Some(false),
            file: Some("src/unrelated.rs".to_string()),
            line: Some(12),
        }],
    };
    let resolved_target = ResolvedRef {
        name: "feature".to_string(),
        commit_id: "b".repeat(40),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "main".to_string(),
        commit_id: "a".repeat(40),
        is_remote: false,
    }];
    let diffs = vec![Diff {
        base: "main".to_string(),
        target: "feature".to_string(),
        base_commit_id: "a".repeat(40),
        target_commit_id: "b".repeat(40),
        files: vec![crate::git::FileChange {
            path: "src/own.rs".to_string(),
            status: crate::git::FileStatus::Modified,
            additions: 1,
            deletions: 0,
        }],
        stats: crate::git::DiffStats {
            files_changed: 1,
            additions: 1,
            deletions: 0,
            copied: 0,
        },
        commits: vec![],
    }];
    let clean_comparison = CleanComparison::for_test(true, true);

    generate_merge_gate(MergeGateInput {
        dir: &summary_dir,
        config: &config,
        ledger: &TaskLedger::new(),
        scope: None,
        checks: &checks,
        heuristics: None,
        inline: &inline,
        breaking: &[],
        rust_api_delta: None,
        coverage: &reporting_empty_coverage(),
        diffs: &diffs,
        skipped_checks: &[],
        resolved_target: &resolved_target,
        resolved_bases: &resolved_bases,
        clean_comparison: clean_comparison.clone(),
        snapshot_integrity: None,
    })
    .expect("generate merge gate");

    let gate: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(summary_dir.join("MERGE_GATE.json")).unwrap())
            .unwrap();
    assert_eq!(gate["decision"]["quality_status"], "incomplete", "{gate}");
    assert_eq!(gate["decision"]["quality_pass"], false, "{gate}");
    assert_eq!(gate["decision"]["analysis_status"], "incomplete", "{gate}");
    assert_eq!(
        gate["decision"]["merge_recommendation"], "review_required",
        "{gate}"
    );
    assert_eq!(gate["decision"]["verdict"], "CONDITIONAL", "{gate}");
    assert_eq!(gate["decision"]["allow_merge"], false, "{gate}");

    // Dashboard context must derive the exact same escalated merge_recommendation and quality_status.
    let review_range =
        ReviewRange::assess(&config, false, &resolved_target, &resolved_bases, &diffs);
    let ctx = build_dashboard_context(DashboardContextInput {
        review_range: &review_range,
        config: &config,
        checks: &checks,
        heuristics: None,
        inline: &inline,
        breaking: vec![],
        rust_api_delta: None,
        coverage: reporting_empty_coverage(),
        diff_dir: tmp.path(),
        skipped_checks: vec![],
        out_dir: tmp.path(),
        diffs: &diffs,
        ownership_map: vec![],
        clean_comparison,
        snapshot_integrity: None,
        provenance: &ProvenanceConsistency::default(),
        scope: None,
    });
    assert_eq!(ctx.quality_status, QualityEvaluationStatus::Incomplete);
    assert!(!ctx.quality_pass);
    assert_eq!(
        ctx.merge_recommendation,
        crate::policy::engine::MergeRecommendation::ReviewRequired
    );
    assert_eq!(ctx.verdict, "CONDITIONAL");
    assert!(!ctx.allow_merge);

    // Neither CLI reader nor MCP reader may emit core_inconsistency.
    let cli_report = crate::output::Report {
        target: "feature".to_string(),
        bases: vec!["main".to_string()],
        diffs: vec![],
        checks: checks.clone(),
        heuristics: None,
        artifacts_dir: tmp.path().to_path_buf(),
        duration: Duration::from_millis(25),
        unchanged: false,
    };
    let cli_summary =
        crate::output::build_cli_json_summary(&config, &cli_report).expect("cli summary");
    assert!(
        !cli_summary
            .caveats
            .iter()
            .any(|c| c.starts_with("core_inconsistency:")),
        "CLI reader flagged core_inconsistency: {:?}",
        cli_summary.caveats
    );

    let mcp_decision = crate::mcp::read::read_decision(tmp.path()).expect("mcp decision");
    assert!(!mcp_decision.normalized, "{:?}", mcp_decision.caveats);
    assert!(
        !mcp_decision
            .caveats
            .iter()
            .any(|c| c.starts_with("core_inconsistency:")),
        "MCP reader flagged core_inconsistency: {:?}",
        mcp_decision.caveats
    );

    // Python contract validator must accept the emitted MERGE_GATE.json cleanly.
    let validator = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/validate_merge_gate.py");
    let output = std::process::Command::new("python3")
        .arg(&validator)
        .arg(summary_dir.join("MERGE_GATE.json"))
        .output()
        .expect("run validate_merge_gate.py");
    assert!(
        output.status.success(),
        "validate_merge_gate.py failed on incomplete error-with-preexisting gate:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn duplicate_skipped_check_in_checks_and_skipped_checks_stays_consistent_across_pack() {
    use crate::checks::SkippedCheck;

    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, merge_base, target_sha) = init_advanced_base_fixture();
    let governor = crate::governor::ResourceGovernor::new();
    let output_dir = publication_home.path().join("dup-skip-pack");

    let mut config = test_config_builder()
        .repo_root(repo.path())
        .target(Some("feature"))
        .bases(&["main"])
        .profile(test_rust_profile(true))
        .execution_mode(ExecutionMode::Standard)
        .run_tests(false)
        .run_lint(false)
        .do_fetch(false)
        .use_cache(false)
        .create_zip(false)
        .build();
    config.allow_project_execution = true;
    config.run_bundle = false;
    config.run_security = false;
    config.run_heuristics = false;
    config.create_dashboard = false;
    config.quiet = true;
    config.output_dir = Some(output_dir.clone());

    let resolved_target = ResolvedRef {
        name: "feature".to_string(),
        commit_id: target_sha.clone(),
        is_remote: false,
    };
    let resolved_bases = [ResolvedRef {
        name: "main".to_string(),
        commit_id: merge_base,
        is_remote: false,
    }];

    // Same check ("Cargo test") appears both in `checks` as CheckStatus::Skipped
    // AND in `skipped_checks`, plus a duplicate skipped entry in `checks`.
    let checks = vec![
        CheckResult {
            name: "Clippy".to_string(),
            status: CheckStatus::Passed,
            duration: Duration::from_millis(12),
            output: String::new(),
            cached: false,
            provenance: None,
        },
        CheckResult {
            name: "Cargo test".to_string(),
            status: CheckStatus::Skipped,
            duration: Duration::ZERO,
            output: "tests disabled".to_string(),
            cached: false,
            provenance: None,
        },
        CheckResult {
            name: "Cargo test".to_string(),
            status: CheckStatus::Skipped,
            duration: Duration::ZERO,
            output: "tests disabled".to_string(),
            cached: false,
            provenance: None,
        },
    ];
    let skipped_checks = vec![
        SkippedCheck {
            id: check_id_from_name("Cargo test"),
            name: "Cargo test".to_string(),
            reason: "tests disabled".to_string(),
        },
        SkippedCheck {
            id: check_id_from_name("Rustfmt"),
            name: "Rustfmt".to_string(),
            reason: "lint disabled".to_string(),
        },
    ];

    let pack = generate(GenerateInput {
        config: &config,
        ledger: &TaskLedger::new(),
        scope: None,
        diffs: &[],
        checks: &checks,
        heuristics: None,
        resolved_target: &resolved_target,
        resolved_bases: &resolved_bases,
        run_start: Instant::now(),
        skipped_checks,
        worktree_clean: Some(true),
        worktree_status_digest: None,
        worktree_dirty_paths: Some(std::collections::BTreeSet::new()),
        worktree_head_sha: Some(target_sha),
        governor: &governor,
    })
    .expect("generate deduplicated pack");

    let run: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/RUN.json")).unwrap())
            .unwrap();
    let gate: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/MERGE_GATE.json")).unwrap())
            .unwrap();
    let provenance: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/PROVENANCE.json")).unwrap())
            .unwrap();
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("report.json")).unwrap()).unwrap();
    let sanity: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/SANITY.json")).unwrap())
            .unwrap();
    let consistency: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json")).unwrap(),
    )
    .unwrap();

    // Expected: 1 executed (Clippy) + 3 unique skipped (Cargo test, heuristics_loctree, Rustfmt) = 4 total.
    let expected_summary = serde_json::json!({
        "executed": 1,
        "passed": 1,
        "failed": 0,
        "warned": 0,
        "skipped": 3,
        "total": 4
    });
    assert_eq!(gate["checks_summary"], expected_summary, "MERGE_GATE.json");
    assert_eq!(run["checks_summary"], expected_summary, "RUN.json");
    assert_eq!(report["checks_summary"], expected_summary, "report.json");
    assert_eq!(
        provenance["checks_summary"], expected_summary,
        "PROVENANCE.json"
    );
    assert_eq!(
        provenance["checks"].as_array().unwrap().len(),
        4,
        "PROVENANCE.json must deduplicate skipped check rows: {provenance}"
    );
    assert_eq!(sanity["valid"], true, "{sanity}");
    assert_eq!(consistency["consistent"], true, "{consistency}");

    // Verify sanity check_counts_consistency fails closed when checks_summary or
    // a runtime-skipped PROVENANCE row is removed.
    let mut missing_summary_report = report.clone();
    missing_summary_report
        .as_object_mut()
        .unwrap()
        .remove("checks_summary");
    fs::write(
        pack.join("report.json"),
        serde_json::to_string_pretty(&missing_summary_report).unwrap(),
    )
    .unwrap();
    let missing_summary_sanity = run_sanity_checks(&pack).expect("sanity");
    assert!(
        !missing_summary_sanity.valid
            && missing_summary_sanity
                .failures
                .iter()
                .any(|f| f.contains("report.json is missing checks_summary")),
        "sanity must fail closed when report.json lacks checks_summary: {:?}",
        missing_summary_sanity.failures
    );

    fs::write(
        pack.join("report.json"),
        serde_json::to_string_pretty(&report).unwrap(),
    )
    .unwrap();
    let mut missing_prov_row = provenance.clone();
    missing_prov_row["checks"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["id"] != "cargo_test");
    fs::write(
        pack.join("00_summary/PROVENANCE.json"),
        serde_json::to_string_pretty(&missing_prov_row).unwrap(),
    )
    .unwrap();
    let missing_prov_sanity = run_sanity_checks(&pack).expect("sanity");
    assert!(
        !missing_prov_sanity.valid
            && missing_prov_sanity
                .failures
                .iter()
                .any(|f| f.contains("PROVENANCE.json is missing check 'cargo_test'")),
        "sanity must fail closed when PROVENANCE.json omits a skipped check: {:?}",
        missing_prov_sanity.failures
    );
}

#[test]
fn missing_sarif_pack_reports_not_run_skip_consistently_across_gate_report_and_ai_index() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path();
    let summary_dir = out.join("00_summary");
    let diff_dir = out.join("10_diff");
    let context_dir = out.join("30_context");
    std::fs::create_dir_all(&summary_dir).expect("summary dir");
    std::fs::create_dir_all(&diff_dir).expect("diff dir");
    std::fs::create_dir_all(&context_dir).expect("context dir");

    let config = create_test_config(PolicyConfig::default());
    let checks = vec![
        CheckResult {
            name: "Semgrep scan".to_string(),
            status: CheckStatus::Skipped,
            duration: Duration::ZERO,
            output: "security disabled".to_string(),
            cached: false,
            provenance: None,
        },
        CheckResult {
            name: "Cargo audit".to_string(),
            status: CheckStatus::Skipped,
            duration: Duration::ZERO,
            output: "project execution not authorized".to_string(),
            cached: false,
            provenance: None,
        },
        build_heuristics_check(None, &config),
    ];
    let diffs = vec![reporting_diff(vec![])];
    let inline = generate_inline_findings(&context_dir, &checks, &diffs, None, None)
        .expect("inline findings");
    assert_eq!(inline.status, "not_run");
    assert_eq!(inline.findings_count, 0);
    assert!(!context_dir.join("INLINE_FINDINGS.sarif").exists());

    let resolved_target = ResolvedRef {
        name: "feature/no-sarif".to_string(),
        commit_id: "1111111111111111111111111111111111111111".to_string(),
        is_remote: false,
    };
    let resolved_bases = vec![ResolvedRef {
        name: "main".to_string(),
        commit_id: "0000000000000000000000000000000000000000".to_string(),
        is_remote: false,
    }];
    let coverage = reporting_empty_coverage();

    generate_merge_gate_test!(
        &summary_dir,
        &config,
        &checks,
        None,
        &inline,
        &[],
        &coverage,
        &[],
        &resolved_target,
        &resolved_bases,
    )
    .expect("merge gate");

    let gate: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(summary_dir.join("MERGE_GATE.json")).expect("read gate"),
    )
    .expect("parse gate");
    assert_eq!(gate["inline_findings"]["status"], "not_run");
    assert_eq!(gate["inline_findings"]["effective_class"], "SKIP");
    assert_eq!(gate["inline_findings"]["file_exists"], false);
    assert!(gate["inline_findings"]["file"].is_null());
    assert!(gate["files"]["inline_findings"].is_null());
    assert_eq!(gate["inline_findings"]["enforcement_disposition"], "clean");

    let mut reader_caveats = Vec::new();
    let tally = crate::gate::read_pack_warning_tally(
        gate.get("checks"),
        gate.get("inline_findings"),
        gate.get("policy"),
        gate["decision"].get("quality_failure_details"),
        true,
        true,
        &mut reader_caveats,
    );
    assert!(
        !tally.has_unreadable_signal,
        "gate reader must accept not_run/SKIP cleanly, caveats: {reader_caveats:?}"
    );
    assert!(
        !reader_caveats.iter().any(|c| c.contains("inline")),
        "gate reader must emit no inline inconsistency caveats: {reader_caveats:?}"
    );

    let clean_comparison = CleanComparison::for_test(true, true);
    let inline_effective_class =
        gate_class_to_str(effective_inline_gate_class(&inline, &clean_comparison));
    assert_eq!(inline_effective_class, "SKIP");
    let ctx = build_dashboard_context(DashboardContextInput {
        review_range: &ReviewRange::default(),
        config: &config,
        checks: &checks,
        heuristics: None,
        inline: &inline,
        breaking: vec![],
        rust_api_delta: None,
        coverage: coverage.clone(),
        diff_dir: &diff_dir,
        skipped_checks: vec![],
        out_dir: out,
        diffs: &diffs,
        ownership_map: vec![],
        clean_comparison,
        snapshot_integrity: None,
        provenance: &ProvenanceConsistency::default(),
        scope: None,
    });

    report::generate(&report::ReportInput {
        dir: out,
        config: &config,
        diffs: &diffs,
        checks: &checks,
        resolved_target: &resolved_target,
        resolved_bases: &resolved_bases,
        ctx: &ctx,
        inline_status: &inline.status,
        inline_effective_class,
        run_started_at: "2026-01-01T00:00:00Z",
        heuristics: None,
        regression: None,
        coverage_history: None,
        provenance: &ProvenanceConsistency::default(),
        scope: None,
    })
    .expect("report.json");
    let report_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(out.join("report.json")).expect("read report"),
    )
    .expect("parse report");
    assert_eq!(report_json["quality"]["sarif"]["status"], "not_run");
    assert_eq!(report_json["quality"]["sarif"]["effective_class"], "SKIP");
    assert_eq!(report_json["quality"]["sarif"]["findings_count"], 0);
    assert!(report_json["quality"]["sarif"].get("sarif_path").is_none());
    assert_eq!(report_json["quality"]["consistency"]["consistent"], true);

    generate_ai_index(out, &config, &diffs, &checks, &coverage).expect("ai index");
    let ai_index = std::fs::read_to_string(out.join("AI_INDEX.md")).expect("read ai index");
    assert!(
        ai_index.contains("Inline findings: `not_run` (`SKIP`"),
        "AI_INDEX.md must surface inline_findings not_run/SKIP, got:\n{ai_index}"
    );
    assert!(
        !ai_index.contains("contextual scanners and SARIF"),
        "AI_INDEX.md must not advertise SARIF when absent, got:\n{ai_index}"
    );
    assert!(
        !ai_index.contains("20_quality/full-checks.log"),
        "AI_INDEX.md must not advertise non-existent full-checks.log, got:\n{ai_index}"
    );
    assert!(
        !ai_index.contains("10_diff/full.patch"),
        "AI_INDEX.md must not advertise non-existent full.patch, got:\n{ai_index}"
    );
}

#[test]
fn reporting_sarif_and_ai_index_keep_class_and_origin_counts_aligned() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let context = tmp.path().join("30_context");
    std::fs::create_dir_all(&context).expect("context dir");

    let semgrep_output = "\
┌──────────────────┐
│ 2 Code Findings  │
└──────────────────┘

    src/changed.rs
    ❯❱ rust.lang.security.audit.example.changed
          Finding in changed file.
          Details: https://sg.run/aaaa

          10┆ let x = touched();

    src/untouched.rs
    ❯❱ rust.lang.security.audit.example.untouched
          Finding in untouched file.
          Details: https://sg.run/bbbb

          20┆ let y = inherited();
";
    let audit = serde_json::json!({
        "vulnerabilities": {
            "found": true,
            "count": 1,
            "list": [{
                "advisory": {
                    "id": "RUSTSEC-2026-0001",
                    "title": "Preexisting dependency advisory",
                    "cvss": {"score": 7.5}
                },
                "package": {"name": "fixture-dep", "version": "1.0.0"},
                "versions": {"patched": [">=1.0.1"]}
            }]
        },
        "warnings": {}
    });
    let mut audit_check = reporting_check("Cargo audit", &audit.to_string());
    let mut provenance = snapshot_provenance("target");
    provenance.command = "cargo audit --json".into();
    provenance.cwd = "/external/checked-project".into();
    provenance.exit_code = Some(1);
    audit_check.provenance = Some(provenance);

    let checks = [
        reporting_check("Semgrep scan", semgrep_output),
        audit_check,
        reporting_check(
            "Pytest",
            "================ FAILURES ================\n___ test_case ___\nE AssertionError: controlled\ntests/test_fixture.py:7: AssertionError\n",
        ),
        reporting_check("API compatibility", "API comparison unavailable"),
    ];
    let diffs = [reporting_diff(vec![])];

    let summary =
        generate_inline_findings(&context, &checks, &diffs, None, None).expect("inline findings");
    assert_eq!(summary.findings_count, 5);

    let sarif = reporting_sarif(tmp.path());
    let rows = sarif["runs"][0]["results"].as_array().expect("results");
    assert_eq!(rows.len(), 5);

    let mut class_counts = [0usize; 4];
    let mut origin_counts = [0usize; 4];
    for row in rows {
        let props = &row["properties"];
        let in_diff = props["in_diff"].as_bool();
        assert_eq!(
            props["classification"].as_str(),
            Some(crate::artifacts::findings::origin_classification(in_diff)),
            "classification must always match in_diff tri-state: {props}"
        );
        match props["finding_class"].as_str() {
            Some("source") => class_counts[0] += 1,
            Some("dependency") => class_counts[1] += 1,
            Some("general") => {
                class_counts[2] += 1;
                assert!(props["in_diff"].is_null());
                assert_eq!(props["classification"], "unclassified");
            }
            _ => class_counts[3] += 1,
        }
        match props["classification"].as_str() {
            Some("introduced") => origin_counts[0] += 1,
            Some("preexisting") => origin_counts[1] += 1,
            Some("unclassified") => origin_counts[2] += 1,
            _ => origin_counts[3] += 1,
        }
    }
    assert_eq!(class_counts, [3, 1, 1, 0]);
    assert_eq!(origin_counts, [1, 2, 2, 0]);

    let config = create_test_config(PolicyConfig::default());
    generate_ai_index(
        tmp.path(),
        &config,
        &diffs,
        &checks,
        &reporting_empty_coverage(),
    )
    .expect("AI index");
    let index = std::fs::read_to_string(tmp.path().join("AI_INDEX.md")).expect("index");
    assert!(index.contains(
        "Observation classes (`properties.finding_class`): 3 source, 1 dependency, 1 general, 0 unknown."
    ));
    assert!(index.contains(
        "Origin is reported separately by `properties.classification` (`properties.in_diff`): 1 introduced, 2 preexisting, 2 unclassified, 0 unknown."
    ));
}

#[test]
fn prv_31_cargo_audit_infra_failure_pack_distinguishes_scanner_unavailability_from_vulnerabilities()
{
    let db_error_output = "\nerror: couldn't fetch advisory database: git operation failed: An IO error occurred when talking to the server\n\
Caused by:\n  -> An IO error occurred when talking to the server\n  -> error sending request for url (https://127.0.0.1:1/nonexistent.git/info/refs?service=git-upload-pack)\n";

    let audit = CheckResult {
        name: "Cargo audit".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(2),
        output: db_error_output.to_string(),
        cached: false,
        provenance: Some(CheckProvenance {
            command: "cargo audit --json".to_string(),
            tool_version: None,
            cwd: ".".to_string(),
            target_sha: None,
            tree_state: None,
            exit_code: Some(1),
            started_at: String::new(),
            finished_at: String::new(),
            hard_fail_signatures: vec![],
            cache_key: None,
            executed_scope: None,
        }),
    };

    let (_home, gate, report, dashboard, pack) =
        cargo_audit_pack_inner(&[], "prv-31-infra", true, audit);

    // Fail-closed blocking semantics remain intact in MERGE_GATE.json and report.json.
    assert_eq!(gate["decision"]["verdict"].as_str(), Some("BLOCK"));
    assert_eq!(gate["decision"]["allow_merge"].as_bool(), Some(false));
    assert_eq!(
        gate["decision"]["policy_allow_merge"].as_bool(),
        Some(false)
    );
    assert_eq!(report["gate"]["verdict"].as_str(), Some("BLOCK"));
    assert_eq!(report["gate"]["allow_merge"].as_bool(), Some(false));
    assert_dashboard_verdict(&dashboard, "BLOCK");

    let blocking = gate["decision"]["blocking_issues"]
        .as_array()
        .expect("blocking_issues");
    assert!(
        blocking.iter().any(|item| {
            item.as_str().is_some_and(|s| {
                s.contains("current-unavailable") && s.contains("no readable advisory report")
            })
        }),
        "expected current-unavailable blocking issue, got: {blocking:?}"
    );
    let caveats = gate["decision"]["review_caveats"]
        .as_array()
        .expect("review_caveats");
    assert!(
        caveats.iter().any(|item| {
            item.as_str()
                .is_some_and(|s| s.contains("Cargo audit baseline: status=current-unavailable"))
        }),
        "expected current-unavailable baseline caveat, got: {caveats:?}"
    );

    // report.json must not miscount error URLs as findings.
    let report_audit = report["checks"]
        .as_array()
        .expect("report checks")
        .iter()
        .find(|row| row["id"] == "cargo_audit")
        .expect("cargo_audit report row");
    assert_eq!(report_audit["status"].as_str(), Some("FAIL"));
    assert!(
        report_audit.get("finding_stats").is_none(),
        "infra failure URL must not fabricate finding_stats: {report_audit}"
    );
    assert!(
        report_audit["error_excerpt"]
            .as_str()
            .is_some_and(|s| s.contains("couldn't fetch advisory database")),
        "expected infra error excerpt in report.json: {report_audit}"
    );

    // Check markdown summaries and dashboard surfaces.
    let failures_summary =
        fs::read_to_string(pack.join("00_summary/FAILURES_SUMMARY.md")).expect("FAILURES_SUMMARY");
    assert!(
        failures_summary.contains("scanner unavailable")
            && failures_summary.contains("audit result unknown"),
        "FAILURES_SUMMARY.md must describe scanner unavailability: {failures_summary}"
    );
    assert!(
        failures_summary.contains("couldn't fetch advisory database"),
        "FAILURES_SUMMARY.md must preserve DB fetch evidence: {failures_summary}"
    );
    assert!(!failures_summary.contains("### Advisories"));

    let merge_gate_md =
        fs::read_to_string(pack.join("00_summary/MERGE_GATE.md")).expect("MERGE_GATE.md");
    assert!(merge_gate_md.contains("`BLOCK`"));
    assert!(merge_gate_md.contains("current-unavailable"));

    let pr_review = fs::read_to_string(pack.join("PR_REVIEW.md")).expect("PR_REVIEW.md");
    assert!(
        pr_review.contains("scanner unavailable") && pr_review.contains("audit result unknown"),
        "PR_REVIEW.md must describe scanner unavailability: {pr_review}"
    );
    assert!(!pr_review.contains("dependency security issue"));

    let review_summary =
        fs::read_to_string(pack.join("REVIEW_SUMMARY.md")).expect("REVIEW_SUMMARY.md");
    assert!(review_summary.contains("`BLOCK`"));
    assert!(review_summary.contains("PR_REVIEW.md"));
    assert!(
        !review_summary
            .split_once("## Review\n")
            .unwrap()
            .1
            .contains("scanner unavailable")
    );

    let ai_index = fs::read_to_string(pack.join("AI_INDEX.md")).expect("AI_INDEX.md");
    assert!(ai_index.contains("`BLOCK`"));
    assert!(ai_index.contains("Allow merge: `false`"));
    assert!(ai_index.contains("current-unavailable"));

    assert!(
        dashboard.contains("Scanner unavailable (advisory DB error)"),
        "dashboard must show scanner unavailability on security card"
    );

    // Sweep EVERY published file in the pack: none may emit vulnerability-found or cargo-audit-fix copy.
    for (path, content) in pack_text_files(&pack) {
        assert!(
            !content.contains("Security vulnerabilities found"),
            "unexpected 'Security vulnerabilities found' in {}: {content}",
            path.display()
        );
        assert!(
            !content.contains("cargo audit fix"),
            "unexpected 'cargo audit fix' in {}: {content}",
            path.display()
        );
    }
}

#[test]
fn prv_31_cargo_audit_real_vulnerabilities_pack_reports_advisories_and_remediation() {
    let audit = CheckResult {
        name: "Cargo audit".to_string(),
        status: CheckStatus::Failed,
        duration: Duration::from_secs(2),
        output: sample_cargo_audit_output(),
        cached: false,
        provenance: Some(CheckProvenance {
            command: "cargo audit --json".to_string(),
            tool_version: None,
            cwd: ".".to_string(),
            target_sha: None,
            tree_state: None,
            exit_code: Some(1),
            started_at: String::new(),
            finished_at: String::new(),
            hard_fail_signatures: vec![],
            cache_key: None,
            executed_scope: None,
        }),
    };

    // Dirty lockfile prevents pre-existing downgrade so the positive control
    // exercises a blocking vulnerability pack end to end.
    let (_home, gate, report, dashboard, pack) =
        cargo_audit_pack_inner(&["Cargo.lock"], "prv-31-positive", true, audit);

    assert_eq!(gate["decision"]["verdict"].as_str(), Some("BLOCK"));
    assert_eq!(gate["decision"]["allow_merge"].as_bool(), Some(false));

    let report_audit = report["checks"]
        .as_array()
        .expect("report checks")
        .iter()
        .find(|row| row["id"] == "cargo_audit")
        .expect("cargo_audit report row");
    assert_eq!(report_audit["finding_stats"]["total_findings"], 2);

    let failures_summary =
        fs::read_to_string(pack.join("00_summary/FAILURES_SUMMARY.md")).expect("FAILURES_SUMMARY");
    assert!(failures_summary.contains("2 security advisories affecting 2 locked dependencies"));
    assert!(failures_summary.contains("### Advisories"));
    assert!(failures_summary.contains("RUSTSEC-2024-0001"));
    assert!(failures_summary.contains("Fix: `>=0.3.2`"));

    let pr_review = fs::read_to_string(pack.join("PR_REVIEW.md")).expect("PR_REVIEW.md");
    assert!(pr_review.contains("dependency security issue in `Cargo.lock`"));
    assert!(pr_review.contains("RUSTSEC-2024-0001, RUSTSEC-2024-0002"));

    assert!(dashboard.contains("2 vulnerabilities"));
}

#[cfg(unix)]
#[test]
fn unrelated_tracked_symlink_does_not_bloat_pack_or_inflate_unknown_sarif_and_review_signals() {
    use std::fmt::Write as _;

    let repo = tempfile::tempdir().unwrap();
    run_git_fixture(repo.path(), &["init"]);
    run_git_fixture(repo.path(), &["config", "user.name", "Test"]);
    run_git_fixture(repo.path(), &["config", "user.email", "test@example.com"]);

    fs::create_dir_all(repo.path().join("app")).unwrap();
    fs::create_dir_all(repo.path().join("core/src")).unwrap();
    fs::create_dir_all(repo.path().join(".grok/skills")).unwrap();

    fs::write(
        repo.path().join("Cargo.toml"),
        concat!(
            "[workspace]\n",
            "members = [\".\", \"core\"]\n",
            "resolver = \"2\"\n\n",
            "[package]\n",
            "name = \"codescribe\"\n",
            "version = \"0.1.0\"\n",
            "edition = \"2024\"\n\n",
            "[lib]\n",
            "path = \"app/lib.rs\"\n\n",
            "[dependencies]\n",
            "serde = { version = \"1\", features = [\"derive\"] }\n",
        ),
    )
    .unwrap();
    fs::write(
        repo.path().join("Cargo.lock"),
        concat!(
            "version = 4\n\n",
            "[[package]]\n",
            "name = \"serde\"\n",
            "version = \"1.0.0\"\n",
            "source = \"registry+https://index.crates.io/\"\n",
            "checksum = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
        ),
    )
    .unwrap();
    fs::write(
        repo.path().join("core/Cargo.toml"),
        "[package]\nname = \"codescribe-core\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();

    let mut app_base = String::new();
    for i in 0..25 {
        let _ = writeln!(
            app_base,
            "#[derive(serde::Serialize)]\npub struct AppItem{i} {{ pub id: usize }}\npub async fn app_fn_{i}() -> usize {{ {i} }}\n"
        );
    }
    let core_base = "pub fn existing_core() {}\n".to_string();
    fs::write(repo.path().join("core/src/lib.rs"), &core_base).unwrap();
    fs::write(repo.path().join("app/lib.rs"), &app_base).unwrap();
    std::os::unix::fs::symlink(
        "../../skills/codescribe",
        repo.path().join(".grok/skills/codescribe"),
    )
    .unwrap();

    run_git_fixture(repo.path(), &["add", "."]);
    run_git_fixture(repo.path(), &["commit", "-m", "base"]);
    let base_oid = git_cmd()
        .current_dir(repo.path())
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let base = String::from_utf8(base_oid.stdout)
        .unwrap()
        .trim()
        .to_owned();

    let mut core_target = core_base;
    core_target.push_str(
        "pub enum BindingReadStatus {\n    Bound,\n    Unbound,\n}\n\npub struct ChannelRosterSnapshot {\n    pub active_channels: usize,\n}\n",
    );
    fs::write(repo.path().join("core/src/lib.rs"), &core_target).unwrap();
    run_git_fixture(repo.path(), &["add", "core/src/lib.rs"]);
    run_git_fixture(repo.path(), &["commit", "-m", "add public types"]);
    let target_oid = git_cmd()
        .current_dir(repo.path())
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let target = String::from_utf8(target_oid.stdout)
        .unwrap()
        .trim()
        .to_owned();

    let git_repo = Repository::open(repo.path()).unwrap();
    let target_ref = ResolvedRef {
        name: "HEAD".into(),
        commit_id: target.clone(),
        is_remote: false,
    };
    let base_ref = ResolvedRef {
        name: "base".into(),
        commit_id: base.clone(),
        is_remote: false,
    };
    let diffs = git_repo
        .generate_diffs(&target_ref, &[base_ref], true)
        .unwrap();

    let output = tempfile::tempdir().unwrap();
    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let pack = generate_fixture_pack_with_ledger_and_diffs(
        repo.path(),
        &output.path().join("pack"),
        &target,
        &base,
        &crate::governor::ResourceGovernor::new(),
        &TaskLedger::new(),
        FixturePackOptions {
            diffs: &diffs,
            ..Default::default()
        },
    )
    .unwrap();

    let report_bytes = fs::read(pack.join("report.json")).unwrap();
    let report: serde_json::Value = serde_json::from_slice(&report_bytes).unwrap();
    assert_eq!(report["quality"]["breaking_changes"]["unknown_count"], 0);
    assert_eq!(
        report["quality"]["breaking_changes"]["rust_api_delta"]["counts"]["added"],
        2
    );
    assert_eq!(
        report["quality"]["breaking_changes"]["rust_api_delta"]["counts"]["unknown"],
        0
    );
    assert_eq!(
        report["quality"]["breaking_changes"]["rust_api_delta"]["diagnostics"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(report["quality"]["sarif"]["findings_count"], 0);
    assert!(!pack.join("30_context/INLINE_FINDINGS.sarif").exists());

    let gate: serde_json::Value =
        serde_json::from_slice(&fs::read(pack.join("00_summary/MERGE_GATE.json")).unwrap())
            .unwrap();
    let caveats = gate["decision"]["review_caveats"].as_array().unwrap();
    assert!(
        caveats
            .iter()
            .all(|c| !c.as_str().unwrap_or_default().contains("unknown finding")),
        "unrelated symlink must not inflate review signals: {caveats:?}"
    );
    assert!(
        caveats
            .iter()
            .all(|c| !c.as_str().unwrap_or_default().contains("public_api_diff")),
        "public_api_diff must not warn on unrelated symlink: {caveats:?}"
    );

    let public_md = fs::read_to_string(pack.join("20_quality/PUBLIC_API_DIFF.md")).unwrap();
    assert_eq!(public_md.matches(".grok/skills/codescribe").count(), 1);
    assert!(public_md.contains("## Added (2 elements)"));
    assert!(!public_md.contains("## Analysis incomplete"));
    assert!(
        public_md.len() < 4096,
        "PUBLIC_API_DIFF.md must stay compact, got {} bytes",
        public_md.len()
    );
    assert!(
        report_bytes.len() < 32_768,
        "report.json must stay compact, got {} bytes",
        report_bytes.len()
    );
}

/// End-to-end coverage consistency proof:
/// A Rust PR whose changed file adds an inline `#[test]` inside `#[cfg(test)] mod tests`
/// with zero separate test files MUST report 1/1 (100%), 0 untested files across
/// `coverage-delta.txt`, `report.json`, `PR_REVIEW.md`, and `REVIEW_SUMMARY.md` with NO
/// `"Coverage alert: ... without test changes"` warning — and planting any contradiction
/// across those files MUST flip `00_summary/CONSISTENCY_CHECK.json` to `consistent: false`.
#[test]
fn inline_tested_rust_pack_is_consistent_and_checker_catches_coverage_contradictions() {
    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());

    let repo_dir = tempfile::tempdir().expect("repo tempdir");
    run_git_fixture(repo_dir.path(), &["init", "-q", "-b", "main"]);
    write_commit_fixture(
        repo_dir.path(),
        "Cargo.toml",
        "[package]\nname = \"inline_pack_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    std::fs::create_dir_all(repo_dir.path().join("src")).expect("src dir");
    let base = write_commit_fixture(
        repo_dir.path(),
        "src/lib.rs",
        "pub fn greet() -> &'static str { \"hi\" }\n",
    );
    run_git_fixture(repo_dir.path(), &["checkout", "-q", "-b", "feature"]);
    let target = write_commit_fixture(
        repo_dir.path(),
        "src/lib.rs",
        "pub fn greet() -> &'static str { \"hello\" }\n\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn greet_returns_hello() {\n\
                 assert_eq!(super::greet(), \"hello\");\n\
             }\n\
         }\n",
    );

    let git_repo = Repository::open(repo_dir.path()).expect("open fixture repo");
    let target_ref = ResolvedRef {
        name: "feature".to_string(),
        commit_id: target.clone(),
        is_remote: false,
    };
    let base_ref = ResolvedRef {
        name: "main".to_string(),
        commit_id: base.clone(),
        is_remote: false,
    };
    let diffs = git_repo
        .generate_diffs(&target_ref, &[base_ref], true)
        .expect("generate fixture diffs");

    let governor = crate::governor::ResourceGovernor::new();
    let output = publication_home.path().join("inline-rust-pack");
    let pack = generate_fixture_pack_with_ledger_and_diffs(
        repo_dir.path(),
        &output,
        &target,
        &base,
        &governor,
        &TaskLedger::new(),
        FixturePackOptions {
            diffs: &diffs,
            ..Default::default()
        },
    )
    .expect("inline rust fixture pack");

    let delta_txt = fs::read_to_string(pack.join("20_quality/coverage-delta.txt")).expect("delta");
    let pr_review = fs::read_to_string(pack.join("PR_REVIEW.md")).expect("PR_REVIEW.md");
    let review_summary =
        fs::read_to_string(pack.join("REVIEW_SUMMARY.md")).expect("REVIEW_SUMMARY.md");
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("report.json")).expect("report.json"))
            .expect("parse report.json");
    let consistency: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json"))
            .expect("CONSISTENCY_CHECK.json"),
    )
    .expect("parse CONSISTENCY_CHECK.json");

    // 1. All artifacts agree on 1/1 (100%) and 0 untested files, with zero false alert.
    assert!(
        delta_txt.contains("Summary: 1/1 changed code files have matching test changes (100%)"),
        "{delta_txt}"
    );
    assert!(
        delta_txt.contains("via changed inline #[cfg(test)] test hunks"),
        "{delta_txt}"
    );
    assert_eq!(report["quality"]["coverage"]["matched"], 1, "{report}");
    assert_eq!(report["quality"]["coverage"]["total"], 1, "{report}");
    assert_eq!(
        report["regression"]["tests"]["untested_code_count"], 0,
        "{report}"
    );
    assert_eq!(
        report["regression"]["tests"]["rust_inline_test_files"],
        serde_json::json!(["src/lib.rs"]),
        "{report}"
    );
    assert!(
        !pr_review.contains("Coverage alert:") && !pr_review.contains("without test changes"),
        "PR_REVIEW.md must not emit zero-test alert when inline tests cover src/lib.rs:\n{pr_review}"
    );
    assert!(
        !review_summary.contains("Coverage alert:")
            && !review_summary.contains("without test changes"),
        "REVIEW_SUMMARY.md must not emit zero-test alert when inline tests cover src/lib.rs:\n{review_summary}"
    );
    assert_eq!(consistency["consistent"], true, "{consistency}");
    assert_eq!(
        report["quality"]["consistency"]["consistent"], true,
        "{}",
        report["quality"]["consistency"]
    );

    // 2. Needle A: inject a zero-test-change alert into PR_REVIEW.md -> caught!
    let contradicting_pr =
        format!("{pr_review}\n- Coverage alert: 1 code files changed without test changes\n");
    fs::write(pack.join("PR_REVIEW.md"), &contradicting_pr).expect("plant PR_REVIEW needle");
    generate_consistency_check(
        &pack.join("00_summary"),
        &pack,
        &[],
        &ProvenanceConsistency::default(),
    )
    .expect("re-run checker for PR_REVIEW needle");
    let check_a: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json")).expect("check_a"),
    )
    .expect("parse check_a");
    assert_eq!(check_a["consistent"], false, "{check_a}");
    assert!(
        check_a["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["field"] == "coverage_narrative"),
        "{check_a}"
    );

    // 3. Needle B: restore PR_REVIEW.md, plant mismatch in REVIEW_SUMMARY.md -> caught!
    fs::write(pack.join("PR_REVIEW.md"), &pr_review).expect("restore PR_REVIEW");
    let contradicting_summary =
        format!("{review_summary}\n- Coverage alert: 1 code files changed without test changes\n");
    fs::write(pack.join("REVIEW_SUMMARY.md"), &contradicting_summary)
        .expect("plant REVIEW_SUMMARY needle");
    generate_consistency_check(
        &pack.join("00_summary"),
        &pack,
        &[],
        &ProvenanceConsistency::default(),
    )
    .expect("re-run checker for REVIEW_SUMMARY needle");
    let check_b: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json")).expect("check_b"),
    )
    .expect("parse check_b");
    assert_eq!(check_b["consistent"], false, "{check_b}");
    assert!(
        check_b["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["field"] == "coverage_narrative"
                && w["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("REVIEW_SUMMARY.md"))),
        "{check_b}"
    );

    // 4. Needle C: restore REVIEW_SUMMARY.md, tamper coverage-delta.txt ratio -> caught!
    fs::write(pack.join("REVIEW_SUMMARY.md"), &review_summary).expect("restore REVIEW_SUMMARY");
    let tampered_delta = delta_txt.replace(
        "Summary: 1/1 changed code files have matching test changes (100%)",
        "Summary: 0/1 changed code files have matching test changes (0%)",
    );
    fs::write(pack.join("20_quality/coverage-delta.txt"), &tampered_delta)
        .expect("plant delta needle");
    generate_consistency_check(
        &pack.join("00_summary"),
        &pack,
        &[],
        &ProvenanceConsistency::default(),
    )
    .expect("re-run checker for delta needle");
    let check_c: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json")).expect("check_c"),
    )
    .expect("parse check_c");
    assert_eq!(check_c["consistent"], false, "{check_c}");
    assert!(
        check_c["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["field"] == "coverage_matched"),
        "{check_c}"
    );
}

#[test]
fn deletion_only_code_pr_stays_consistent_without_false_coverage_alert() {
    let repo_dir = tempfile::tempdir().expect("repo dir");
    let publication_home = tempfile::tempdir().expect("publication home");
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());

    run_git_fixture(repo_dir.path(), &["init", "-q", "-b", "main"]);
    write_commit_fixture(
        repo_dir.path(),
        "Cargo.toml",
        "[package]\nname = \"delete_only_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    std::fs::create_dir_all(repo_dir.path().join("src")).expect("src dir");
    let base = write_commit_fixture(
        repo_dir.path(),
        "src/legacy.rs",
        "pub fn obsolete() -> u32 { 42 }\n",
    );
    run_git_fixture(repo_dir.path(), &["checkout", "-q", "-b", "remove-legacy"]);
    run_git_fixture(repo_dir.path(), &["rm", "-q", "src/legacy.rs"]);
    run_git_fixture(
        repo_dir.path(),
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.com",
            "commit",
            "-q",
            "-m",
            "chore: remove legacy module",
        ],
    );
    let target = String::from_utf8(
        git_cmd()
            .args(["rev-parse", "HEAD"])
            .current_dir(repo_dir.path())
            .output()
            .expect("rev-parse HEAD")
            .stdout,
    )
    .expect("utf8 head")
    .trim()
    .to_string();

    let git_repo = Repository::open(repo_dir.path()).expect("open fixture repo");
    let target_ref = ResolvedRef {
        name: "remove-legacy".to_string(),
        commit_id: target.clone(),
        is_remote: false,
    };
    let base_ref = ResolvedRef {
        name: "main".to_string(),
        commit_id: base.clone(),
        is_remote: false,
    };
    let diffs = git_repo
        .generate_diffs(&target_ref, &[base_ref], true)
        .expect("generate fixture diffs");

    let governor = crate::governor::ResourceGovernor::new();
    let output = publication_home.path().join("delete-only-pack");
    let pack = generate_fixture_pack_with_ledger_and_diffs(
        repo_dir.path(),
        &output,
        &target,
        &base,
        &governor,
        &TaskLedger::new(),
        FixturePackOptions {
            diffs: &diffs,
            ..Default::default()
        },
    )
    .expect("deletion-only fixture pack");

    let pr_review = fs::read_to_string(pack.join("PR_REVIEW.md")).expect("PR_REVIEW.md");
    let review_summary =
        fs::read_to_string(pack.join("REVIEW_SUMMARY.md")).expect("REVIEW_SUMMARY.md");
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("report.json")).expect("report.json"))
            .expect("parse report.json");
    let consistency: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json"))
            .expect("CONSISTENCY_CHECK.json"),
    )
    .expect("parse CONSISTENCY_CHECK.json");

    assert!(
        !pr_review.contains("Coverage alert:") && !pr_review.contains("without test changes"),
        "deletion-only PR must not emit zero-test alert in PR_REVIEW.md:\n{pr_review}"
    );
    assert!(
        !review_summary.contains("Coverage alert:")
            && !review_summary.contains("without test changes"),
        "deletion-only PR must not emit zero-test alert in REVIEW_SUMMARY.md:\n{review_summary}"
    );
    assert_eq!(report["quality"]["coverage"]["total"], 0, "{report}");
    assert_eq!(report["quality"]["coverage"]["matched"], 0, "{report}");
    assert_eq!(report["quality"]["coverage"]["measured"], false, "{report}");
    assert!(
        report["quality"]["coverage"]["heuristic_ratio"].is_null(),
        "{report}"
    );
    assert_eq!(
        report["quality"]["consistency"]["consistent"], true,
        "{}",
        report["quality"]["consistency"]
    );
    assert_eq!(consistency["consistent"], true, "{consistency}");
}

#[test]
fn integration_pr91_pr100_selftest_shell_deleted_and_rust_inline_hunks_under_ts_import_v9() {
    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());

    let repo_dir = tempfile::tempdir().expect("repo tempdir");
    run_git_fixture(repo_dir.path(), &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(repo_dir.path().join("scripts")).expect("scripts dir");
    std::fs::create_dir_all(repo_dir.path().join("src")).expect("src dir");
    write_commit_fixture(
        repo_dir.path(),
        "Cargo.toml",
        "[package]\nname = \"combo_91_100\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_commit_fixture(
        repo_dir.path(),
        "scripts/deploy.sh",
        "#!/usr/bin/env sh\necho deploy-v1\n",
    );
    write_commit_fixture(
        repo_dir.path(),
        "scripts/deploy-selftest.sh",
        "#!/usr/bin/env sh\n. ./deploy.sh\n",
    );
    write_commit_fixture(
        repo_dir.path(),
        "scripts/legacy.sh",
        "#!/usr/bin/env sh\necho legacy\n",
    );
    write_commit_fixture(
        repo_dir.path(),
        "src/untouched_inline.rs",
        "pub fn alpha() -> i32 { 1 }\n\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn alpha_is_one() {\n\
                 assert_eq!(super::alpha(), 1);\n\
             }\n\
         }\n",
    );
    let base = write_commit_fixture(
        repo_dir.path(),
        "src/touched_inline.rs",
        "pub fn beta() -> i32 { 1 }\n\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn beta_is_one() {\n\
                 assert_eq!(super::beta(), 1);\n\
             }\n\
         }\n",
    );

    run_git_fixture(repo_dir.path(), &["checkout", "-q", "-b", "feature"]);
    // 1. Shell script + matching -selftest.sh (#91)
    std::fs::write(
        repo_dir.path().join("scripts/deploy.sh"),
        "#!/usr/bin/env sh\necho deploy-v2\n",
    )
    .expect("update deploy.sh");
    std::fs::write(
        repo_dir.path().join("scripts/deploy-selftest.sh"),
        "#!/usr/bin/env sh\n. ./deploy.sh\necho ok\n",
    )
    .expect("update deploy-selftest.sh");
    // 2. Rust file changing production code ONLY — untouched inline #[cfg(test)] must NOT count (#100)
    std::fs::write(
        repo_dir.path().join("src/untouched_inline.rs"),
        "pub fn alpha() -> i32 { 2 }\n\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn alpha_is_one() {\n\
                 assert_eq!(super::alpha(), 1);\n\
             }\n\
         }\n",
    )
    .expect("update untouched_inline.rs");
    // 3. Rust file adding a new inline #[test] inside #[cfg(test)] (#100)
    std::fs::write(
        repo_dir.path().join("src/touched_inline.rs"),
        "pub fn beta() -> i32 { 2 }\n\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn beta_is_one() {\n\
                 assert_eq!(super::beta(), 1);\n\
             }\n\
             #[test]\n\
             fn beta_is_two() {\n\
                 assert_eq!(super::beta(), 2);\n\
             }\n\
         }\n",
    )
    .expect("update touched_inline.rs");
    // 4. Deleted shell script — deletion must not inflate total_source (#91 + #100)
    run_git_fixture(repo_dir.path(), &["rm", "-q", "scripts/legacy.sh"]);
    run_git_fixture(repo_dir.path(), &["add", "-A"]);
    run_git_fixture(
        repo_dir.path(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "combined selftest + rust inline hunk + deleted sh",
        ],
    );
    let target = String::from_utf8(
        git_cmd()
            .args(["rev-parse", "HEAD"])
            .current_dir(repo_dir.path())
            .output()
            .expect("rev-parse HEAD")
            .stdout,
    )
    .expect("utf8 sha")
    .trim()
    .to_string();

    let git_repo = Repository::open(repo_dir.path()).expect("open fixture repo");
    let target_ref = ResolvedRef {
        name: "feature".to_string(),
        commit_id: target.clone(),
        is_remote: false,
    };
    let base_ref = ResolvedRef {
        name: "main".to_string(),
        commit_id: base.clone(),
        is_remote: false,
    };
    let diffs = git_repo
        .generate_diffs(&target_ref, &[base_ref], true)
        .expect("generate fixture diffs");

    let governor = crate::governor::ResourceGovernor::new();
    let output = publication_home.path().join("combo-91-100-pack");
    let pack = generate_fixture_pack_with_ledger_and_diffs(
        repo_dir.path(),
        &output,
        &target,
        &base,
        &governor,
        &TaskLedger::new(),
        FixturePackOptions {
            diffs: &diffs,
            ..Default::default()
        },
    )
    .expect("generate combined 91+100 pack");

    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("report.json")).unwrap()).unwrap();
    let consistency: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json")).unwrap(),
    )
    .unwrap();
    let delta_txt = fs::read_to_string(pack.join("20_quality/coverage-delta.txt")).unwrap();

    // Active changed source files: scripts/deploy.sh, src/untouched_inline.rs, src/touched_inline.rs (3 total; scripts/legacy.sh deleted)
    // Covered: scripts/deploy.sh (-> deploy-selftest.sh) + src/touched_inline.rs (inline test hunk) = 2/3 (66%)
    // Uncovered: src/untouched_inline.rs = 1
    assert_eq!(report["quality"]["coverage"]["total"], 3, "{report}");
    assert_eq!(report["quality"]["coverage"]["matched"], 2, "{report}");
    assert_eq!(
        report["regression"]["tests"]["untested_code_count"], 1,
        "{report}"
    );
    assert_eq!(
        report["regression"]["tests"]["metric_fingerprint"],
        "source_test_change_match/runner-binding-v16",
        "{report}"
    );
    assert_eq!(
        report["regression"]["tests"]["rust_inline_test_files"],
        serde_json::json!(["src/touched_inline.rs"]),
        "{report}"
    );
    assert!(
        delta_txt.contains("Summary: 2/3 changed code files have matching test changes (66%)"),
        "{delta_txt}"
    );
    assert!(
        delta_txt.contains("scripts/deploy.sh  <->  scripts/deploy-selftest.sh"),
        "{delta_txt}"
    );
    assert!(delta_txt.contains("src/untouched_inline.rs"), "{delta_txt}");
    assert_eq!(
        report["quality"]["consistency"]["consistent"], true,
        "{}",
        report["quality"]["consistency"]
    );
    assert_eq!(consistency["consistent"], true, "{consistency}");
}

#[test]
fn integration_pr92_pr101_pr102_heuristics_only_with_skipped_code_checks_pack_is_consistent_and_valid()
 {
    use crate::checks::SkippedCheck;
    use crate::heuristics::{
        DeadExport, HeuristicsRegression, HeuristicsResult, HeuristicsSummary, LoctreeAnalysis,
    };

    let publication_home = tempfile::tempdir().unwrap();
    let _home = crate::config::override_test_prview_home(publication_home.path().to_path_buf());
    let (repo, merge_base, target_sha) = init_advanced_base_fixture();
    let governor = crate::governor::ResourceGovernor::new();
    let output_dir = publication_home.path().join("combo-92-101-102-pack");

    let mut config = test_config_builder()
        .repo_root(repo.path())
        .target(Some("feature"))
        .bases(&["main"])
        .profile(test_rust_profile(true))
        .execution_mode(ExecutionMode::Standard)
        .run_tests(false)
        .run_lint(false)
        .do_fetch(false)
        .use_cache(false)
        .create_zip(false)
        .build();
    config.remote_only = true;
    config.run_bundle = false;
    config.run_security = false;
    config.run_heuristics = true;
    config.create_dashboard = true;
    config.quiet = true;
    config.output_dir = Some(output_dir);

    // Measured baseline showing net improvement (#92): heuristics_loctree must pass, not warn,
    // even while 2 pre-existing dead exports remain in the whole-repository snapshot.
    let mut loctree = LoctreeAnalysis {
        available: true,
        dead_exports: vec![
            DeadExport {
                file: "src/legacy.rs".to_string(),
                symbol: "old_a".to_string(),
                line: Some(10),
                confidence: "high".to_string(),
            },
            DeadExport {
                file: "src/legacy.rs".to_string(),
                symbol: "old_b".to_string(),
                line: Some(20),
                confidence: "high".to_string(),
            },
        ],
        ..Default::default()
    };
    loctree.stats.total_files = 10;
    loctree.stats.total_loc = 400;
    let heuristics = HeuristicsResult {
        loctree: Some(loctree),
        summary: HeuristicsSummary {
            dead_exports: 2,
            circular_imports: 0,
            dead_parrots: 0,
            exact_twins: 0,
            total_files: 10,
            total_loc: 400,
        },
        regression: Some(HeuristicsRegression {
            base_scanned_files: Some(10),
            base_sha: merge_base[..7].to_string(),
            target_sha: target_sha[..7].to_string(),
            dead_exports_delta: -2,
            cycles_delta: 0,
            dead_parrots_delta: 0,
            base_dead_exports: 4,
            target_dead_exports: 2,
            base_circular_imports: 0,
            target_circular_imports: 0,
            base_dead_parrots: 0,
            target_dead_parrots: 0,
            regression_detected: false,
            improvement_detected: true,
        }),
        ..Default::default()
    };

    let resolved_target = ResolvedRef {
        name: "feature".to_string(),
        commit_id: target_sha.clone(),
        is_remote: false,
    };
    let resolved_bases = [ResolvedRef {
        name: "main".to_string(),
        commit_id: merge_base,
        is_remote: false,
    }];
    let skipped_checks = vec![
        ("Cargo check", "fast remote-only preset"),
        ("Clippy", "fast remote-only preset"),
        ("Rustfmt", "fast remote-only preset"),
        (
            "Cargo test",
            "project execution not authorized; use --allow-project-execution (NOT_RUN)",
        ),
        ("Semgrep scan", "security disabled"),
        ("Cargo audit", "security disabled"),
    ]
    .into_iter()
    .map(|(name, reason)| SkippedCheck {
        id: check_id_from_name(name),
        name: name.to_string(),
        reason: reason.to_string(),
    })
    .collect();

    let pack = generate(GenerateInput {
        config: &config,
        ledger: &TaskLedger::new(),
        scope: None,
        diffs: &[],
        checks: &[],
        heuristics: Some(&heuristics),
        resolved_target: &resolved_target,
        resolved_bases: &resolved_bases,
        run_start: Instant::now(),
        skipped_checks,
        worktree_clean: Some(true),
        worktree_status_digest: None,
        worktree_dirty_paths: Some(std::collections::BTreeSet::new()),
        worktree_head_sha: Some(target_sha),
        governor: &governor,
    })
    .expect("generate combined 92+101+102 pack");

    let gate: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/MERGE_GATE.json")).unwrap())
            .unwrap();
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("report.json")).unwrap()).unwrap();
    let consistency: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(pack.join("00_summary/CONSISTENCY_CHECK.json")).unwrap(),
    )
    .unwrap();
    let sanity: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(pack.join("00_summary/SANITY.json")).unwrap())
            .unwrap();
    let ai_index = fs::read_to_string(pack.join("AI_INDEX.md")).unwrap();

    // #92: heuristics_loctree net-improvement passes without false warning.
    let loctree_row = gate["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "heuristics_loctree")
        .expect("heuristics_loctree gate row");
    assert_eq!(loctree_row["status"], "passed", "{loctree_row}");

    // #101: heuristics_loctree-only + skipped code checks -> quality_status = not_evaluated.
    assert_eq!(gate["checks_summary"]["executed"], 1, "{gate}");
    assert_eq!(gate["checks_summary"]["passed"], 1, "{gate}");
    assert_eq!(gate["checks_summary"]["skipped"], 6, "{gate}");
    assert_eq!(gate["checks_summary"]["total"], 7, "{gate}");
    assert_eq!(
        gate["decision"]["quality_status"], "not_evaluated",
        "{gate}"
    );
    assert_eq!(gate["decision"]["quality_pass"], false, "{gate}");
    assert_eq!(gate["decision"]["allow_merge"], false, "{gate}");
    assert_eq!(gate["decision"]["verdict"], "CONDITIONAL", "{gate}");

    // #102: inline findings not_run / SKIP and no SARIF emitted.
    assert_eq!(gate["inline_findings"]["status"], "not_run", "{gate}");
    assert_eq!(gate["inline_findings"]["effective_class"], "SKIP", "{gate}");
    assert_eq!(gate["inline_findings"]["file_exists"], false, "{gate}");
    assert_eq!(report["quality"]["sarif"]["status"], "not_run", "{report}");
    assert_eq!(
        report["quality"]["sarif"]["effective_class"], "SKIP",
        "{report}"
    );
    assert!(
        ai_index.contains("- Quality status: `not_evaluated`"),
        "{ai_index}"
    );
    assert!(
        ai_index.contains("Inline findings: `not_run` (`SKIP`"),
        "{ai_index}"
    );

    // Consistency + Sanity both pass without tautologies.
    assert_eq!(
        report["quality"]["consistency"]["consistent"], true,
        "{report}"
    );
    assert_eq!(consistency["consistent"], true, "{consistency}");
    assert_eq!(sanity["valid"], true, "{sanity}");
    for check in sanity["checks"].as_array().unwrap() {
        assert_eq!(check["passed"], true, "{check}");
    }

    // validate_merge_gate.py passes cleanly on schema 3.2 output.
    let validator = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/validate_merge_gate.py");
    let output = std::process::Command::new("python3")
        .arg(&validator)
        .arg(pack.join("00_summary/MERGE_GATE.json"))
        .output()
        .expect("run validate_merge_gate.py");
    assert!(
        output.status.success(),
        "validate_merge_gate.py failed on combined 92+101+102 gate:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
