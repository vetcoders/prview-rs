//! Pure synthetic dispatch controls: no external commands or scanners.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) fn fixture() -> (tempfile::TempDir, tempfile::TempDir, Config) {
    let parent = std::env::temp_dir().join("caller-guard-fixtures");
    std::fs::create_dir_all(&parent).unwrap();
    let root = tempfile::tempdir_in(&parent).unwrap();
    let home = tempfile::tempdir_in(&parent).unwrap();
    let mut options = git2::RepositoryInitOptions::new();
    options.initial_head("main");
    let repo = git2::Repository::init_opts(root.path(), &options).unwrap();
    std::fs::write(root.path().join("source.txt"), "original\n").unwrap();
    std::fs::write(root.path().join(".gitignore"), ".generated/\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(Path::new("source.txt")).unwrap();
    index.add_path(Path::new(".gitignore")).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "fixture", &tree, &[])
        .unwrap();
    let mut config = crate::config::test_config();
    config.repo_root = root.path().to_path_buf();
    config.target = None;
    config.pinned_target = None;
    config.pinned_diff_bases = None;
    config.quiet = true;
    config.json = true;
    (root, home, config)
}

struct Mock {
    name: &'static str,
    mutation: Option<&'static str>,
    ran: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Check for Mock {
    fn name(&self) -> &str {
        self.name
    }
    fn check_eligibility(&self, _: &Config) -> CheckEligibility {
        CheckEligibility::Run
    }
    fn cache_key(&self, _: &Config) -> Option<String> {
        Some(self.name.into())
    }
    async fn run(&self, config: &Config) -> Result<CheckResult> {
        self.ran.fetch_add(1, Ordering::SeqCst);
        match self.mutation {
            Some("tracked") => std::fs::write(config.repo_root.join("source.txt"), "modified\n")?,
            Some("untracked") => {
                std::fs::write(config.repo_root.join("new-source.txt"), "new source\n")?
            }
            Some("index") => {
                let repo = git2::Repository::open(&config.repo_root)?;
                let mut index = repo.index()?;
                index.remove_path(Path::new("source.txt"))?;
                index.write()?;
            }
            Some("head") => git2::Repository::open(&config.repo_root)?.set_head_detached(
                git2::Repository::open(&config.repo_root)?
                    .head()?
                    .target()
                    .unwrap(),
            )?,
            Some("ignored") => {
                std::fs::create_dir(config.repo_root.join(".generated"))?;
                std::fs::write(config.repo_root.join(".generated/output"), "generated\n")?;
            }
            _ => {}
        }
        Ok(CheckResult {
            name: self.name.into(),
            status: CheckStatus::Passed,
            duration: Duration::ZERO,
            output: "mock".into(),
            cached: false,
            provenance: None,
        })
    }
}

async fn run_mock_pair(
    config: &Config,
    home: &Path,
    mutation: Option<&'static str>,
    events: bool,
) -> (
    Result<(Vec<CheckResult>, Vec<SkippedCheck>)>,
    usize,
    usize,
    bool,
) {
    let first = Arc::new(AtomicUsize::new(0));
    let queued = Arc::new(AtomicUsize::new(0));
    let cache = Cache::with_dir(home.join("cache"), true);
    let probe = Cache::with_dir(home.join("cache"), true);
    let checks: Vec<Box<dyn Check>> = vec![
        Box::new(Mock {
            name: "Guard writer",
            mutation,
            ran: Arc::clone(&first),
        }),
        Box::new(Mock {
            name: "Guard queued",
            mutation: None,
            ran: Arc::clone(&queued),
        }),
    ];
    let ledger = TaskLedger::new();
    let governor = Arc::new(ResourceGovernor::with_budget(1, 1));
    let result = if events {
        run_all_checks_with_events(checks, cache, config, &ledger, &governor, |_| {}).await
    } else {
        run_all_checks(checks, cache, config, &ledger, &governor).await
    };
    (
        result,
        first.load(Ordering::SeqCst),
        queued.load(Ordering::SeqCst),
        probe.get("Guard writer", "Guard writer").is_some(),
    )
}

#[tokio::test]
async fn issue69_caller_guard_headless_refuses_drift_and_queued_cache() {
    for mutation in ["tracked", "untracked", "index", "head"] {
        let (_root, home, config) = fixture();
        let _home = crate::config::override_test_prview_home(home.path());
        let (outcome, first, queued, cached) =
            run_mock_pair(&config, home.path(), Some(mutation), false).await;
        assert!(
            outcome.is_err(),
            "caller {mutation} drift must abort dispatch"
        );
        assert_eq!(first, 1);
        assert_eq!(
            queued, 0,
            "queued check must never start after observed drift"
        );
        assert!(!cached, "a source-mutating result must not enter cache");
        let text = outcome.unwrap_err().to_string();
        assert!(text.contains("caller drift"), "{text}");
        assert!(
            home.path().join("diagnostics").is_dir(),
            "durable evidence outside a normal pack"
        );
        assert!(!home.path().join("index.jsonl").exists());
        assert!(!home.path().join("runs").exists());
    }
}

#[tokio::test]
async fn issue69_caller_guard_event_dispatcher_refuses_drift() {
    let (_root, home, config) = fixture();
    let _home = crate::config::override_test_prview_home(home.path());
    let (outcome, _, queued, cached) =
        run_mock_pair(&config, home.path(), Some("tracked"), true).await;
    assert!(
        outcome.is_err(),
        "TUI must propagate source drift before pack publication"
    );
    assert_eq!(queued, 0);
    assert!(!cached);
}

#[tokio::test]
async fn issue69_caller_guard_allows_initial_dirty_and_ignored_output() {
    let (root, home, config) = fixture();
    std::fs::write(root.path().join("source.txt"), "initial dirt\n").unwrap();
    std::fs::write(root.path().join("untracked.txt"), "initial source\n").unwrap();
    let _home = crate::config::override_test_prview_home(home.path());
    let (outcome, first, queued, _) =
        run_mock_pair(&config, home.path(), Some("ignored"), false).await;
    assert!(
        outcome.is_ok(),
        "initial dirty source and Git-ignored output are legitimate"
    );
    assert_eq!((first, queued), (1, 1));
}

#[tokio::test]
async fn issue69_caller_guard_latched_check_is_never_executed() {
    let (root, home, config) = fixture();
    let _home = crate::config::override_test_prview_home(home.path());
    let ledger = TaskLedger::new();
    ledger
        .initialize_caller_guard(&config.repo_root)
        .await
        .unwrap();
    std::fs::write(root.path().join("source.txt"), "modified\n").unwrap();
    assert!(
        ledger
            .verify_caller("mock-observation", None)
            .await
            .is_err()
    );
    let ran = Arc::new(AtomicUsize::new(0));
    let cache = Cache::with_dir(home.path().join("cache"), true);
    let result = execute_live_check(
        Box::new(Mock {
            name: "Guard delayed",
            mutation: None,
            ran: Arc::clone(&ran),
        }),
        &config,
        &cache,
        Some(&ledger),
    )
    .await;
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    assert!(result.provenance.is_none());
    assert!(ledger.ensure_caller_valid().is_err());
}

#[tokio::test]
async fn issue69_caller_guard_fatal_dispatch_drops_active_mock_future() {
    struct DropMarker(Arc<AtomicUsize>);
    impl Drop for DropMarker {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    struct ParallelMock {
        active: bool,
        ready: Arc<tokio::sync::Notify>,
        dropped: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl Check for ParallelMock {
        fn name(&self) -> &str {
            if self.active {
                "Guard active"
            } else {
                "Guard parallel writer"
            }
        }
        fn check_eligibility(&self, _: &Config) -> CheckEligibility {
            CheckEligibility::Run
        }
        fn resource_weight(&self) -> crate::governor::Weight {
            crate::governor::Weight::Light
        }
        async fn run(&self, config: &Config) -> Result<CheckResult> {
            if self.active {
                let _drop = DropMarker(Arc::clone(&self.dropped));
                self.ready.notify_one();
                std::future::pending::<()>().await;
                unreachable!();
            }
            self.ready.notified().await;
            std::fs::write(config.repo_root.join("source.txt"), "modified\n")?;
            Ok(CheckResult {
                name: self.name().into(),
                status: CheckStatus::Passed,
                duration: Duration::ZERO,
                output: "mock".into(),
                cached: false,
                provenance: None,
            })
        }
    }
    let (_root, home, config) = fixture();
    let _home = crate::config::override_test_prview_home(home.path());
    let ready = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let checks: Vec<Box<dyn Check>> = [true, false]
        .into_iter()
        .map(|active| {
            Box::new(ParallelMock {
                active,
                ready: Arc::clone(&ready),
                dropped: Arc::clone(&dropped),
            }) as Box<dyn Check>
        })
        .collect();
    let ledger = TaskLedger::new();
    let governor = Arc::new(ResourceGovernor::with_budget(2, 1));
    let cache = Cache::with_dir(home.path().join("cache"), false);
    // The fatal path starts when the guard detects the change. Initial Git
    // reads and the two pre-admission checks run on the blocking pool and can
    // still be queued when a busy test machine reaches two seconds.
    let dispatch = run_all_checks(checks, cache, &config, &ledger, &governor);
    tokio::pin!(dispatch);
    let detected = async {
        while ledger.ensure_caller_valid().is_ok() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let outcome = tokio::select! {
        result = &mut dispatch => result,
        ready = tokio::time::timeout(Duration::from_secs(20), detected) => {
            ready.expect("the guard never detected the tracked change");
            tokio::time::timeout(Duration::from_secs(2), &mut dispatch)
                .await
                .expect("dispatcher retained the active mock after fatal drift")
        }
    };
    let error = outcome.expect_err("the other check modified a tracked file");
    assert!(is_caller_drift(&error), "{error:#}");
    assert!(
        !governor.is_cancelled(),
        "source drift is not operator cancellation"
    );
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        1,
        "fatal Result drops the active future"
    );
}

#[tokio::test]
async fn issue69_caller_guard_internal_storage_does_not_preempt_real_drift_detection() {
    for events in [false, true] {
        let (root, home, mut config) = fixture();
        let storage = root.path().join("new-home");
        config.output_dir = Some(home.path().join("external-output"));
        let _home = crate::config::override_test_prview_home(&storage);
        let (outcome, first, queued, cached) =
            run_mock_pair(&config, &storage, Some("tracked"), events).await;
        assert!(outcome.is_err());
        assert_eq!((first, queued), (1, 0));
        assert!(!cached);
        assert!(!config.output_dir.as_ref().unwrap().exists());
    }
}

/// Latches a caller drift and then fires the run's deadline, all before its
/// future yields again: the dispatcher sees the drift error and the cancel in
/// the same poll.
struct DriftAtTheDeadline {
    ledger: Arc<TaskLedger>,
    cache_dir: std::path::PathBuf,
}

#[async_trait::async_trait]
impl Check for DriftAtTheDeadline {
    fn name(&self) -> &str {
        "Drifter"
    }
    fn check_eligibility(&self, _: &Config) -> CheckEligibility {
        CheckEligibility::Run
    }
    async fn run(&self, config: &Config) -> Result<CheckResult> {
        // "Done" has finished, caller verified, once its result is cached.
        let waited = std::time::Instant::now();
        while Cache::with_dir(self.cache_dir.clone(), true)
            .get("Done", "Done")
            .is_none()
        {
            assert!(
                waited.elapsed() < Duration::from_secs(20),
                "Done never finished"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::fs::write(config.repo_root.join("source.txt"), "modified\n")?;
        assert!(self.ledger.verify_caller("drifter", None).await.is_err());
        crate::governor::current_child_governor()
            .expect("checks run inside the governor's child scope")
            .cancel_with(crate::governor::CancelReason::Deadline {
                budget: Duration::from_secs(60),
            });
        Ok(CheckResult {
            name: "Drifter".into(),
            status: CheckStatus::Passed,
            duration: Duration::ZERO,
            output: "real output before the deadline".into(),
            cached: false,
            provenance: None,
        })
    }
}

/// A caller drift surfacing in the same poll as the deadline must not discard
/// what finished: both dispatchers end the stage as the deadline would, with
/// the drift recorded so the finished results become untrusted diagnostics.
#[tokio::test]
async fn a_drift_coinciding_with_the_deadline_keeps_the_evidence() {
    for events in [false, true] {
        let (_root, home, config) = fixture();
        let _home = crate::config::override_test_prview_home(home.path());
        let ledger = Arc::new(TaskLedger::new());
        let checks: Vec<Box<dyn Check>> = vec![
            Box::new(Mock {
                name: "Done",
                mutation: None,
                ran: Arc::new(AtomicUsize::new(0)),
            }),
            Box::new(DriftAtTheDeadline {
                ledger: Arc::clone(&ledger),
                cache_dir: home.path().join("cache"),
            }),
        ];
        let cache = Cache::with_dir(home.path().join("cache"), true);
        let governor = Arc::new(ResourceGovernor::with_budget(4, 2));
        let outcome = if events {
            run_all_checks_with_events(checks, cache, &config, &ledger, &governor, |_| {}).await
        } else {
            run_all_checks(checks, cache, &config, &ledger, &governor).await
        };
        let error = outcome.expect_err("a stopped run has no results");
        assert!(
            crate::governor::is_cancellation(&error),
            "events={events}: {error:#}"
        );
        let evidence = error
            .downcast_ref::<ChecksInterrupted>()
            .expect("the stage keeps what it had done");
        assert!(
            evidence
                .caller_drift
                .as_deref()
                .is_some_and(|drift| drift.contains("caller drift")),
            "events={events}: {:?}",
            evidence.caller_drift
        );
        let finished: Vec<&str> = evidence
            .finished
            .iter()
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(finished, ["Done"], "events={events}");
        assert!(
            evidence
                .partial_outputs
                .get("Drifter")
                .is_some_and(|s| s.contains("real output before the deadline")),
            "drift must not erase the interrupted tool's partial log, events={events}"
        );
    }
}

/// The worker has claimed the children, but has yet to publish the flag
/// that releases waiters. Even a simultaneous fatal error must retain them.
#[tokio::test]
async fn drift_cannot_release_commands_during_cancellation_handoff() {
    for events in [false, true] {
        let (_root, home, config) = fixture();
        let _home = crate::config::override_test_prview_home(home.path());
        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::with_budget(1, 1));
        let checks: Vec<Box<dyn Check>> = vec![Box::new(Mock {
            name: "Writer",
            mutation: Some("tracked"),
            ran: Arc::new(AtomicUsize::new(0)),
        })];
        let cache = Cache::with_dir(home.path().join("cache"), false);
        let handoff = governor.start_termination_handoff();
        let run = async {
            if events {
                run_all_checks_with_events(checks, cache, &config, &ledger, &governor, |_| {}).await
            } else {
                run_all_checks(checks, cache, &config, &ledger, &governor).await
            }
        };
        tokio::pin!(run);
        let drifted = async {
            while ledger.ensure_caller_valid().is_ok() {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            biased;
            result = &mut run => panic!("released before the handoff: {result:?}"),
            done = tokio::time::timeout(Duration::from_secs(5), drifted) => done.unwrap(),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut run)
                .await
                .is_err()
        );
        governor.cancel();
        drop(handoff);
        let error = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .unwrap()
            .unwrap_err();
        assert!(crate::governor::is_cancellation(&error));
        let evidence = error.downcast_ref::<ChecksInterrupted>().unwrap();
        assert!(evidence.caller_drift.is_some());
        assert!(evidence.finished.is_empty());
    }
}

#[tokio::test]
async fn a_drift_at_final_verification_keeps_evidence_only_on_cancel() {
    for cancel in [false, true] {
        let (root, home, config) = fixture();
        let _home = crate::config::override_test_prview_home(home.path());
        let ledger = TaskLedger::new();
        let governor = Arc::new(ResourceGovernor::with_budget(1, 1));
        let checks: Vec<Box<dyn Check>> = vec![Box::new(Mock {
            name: "Done",
            mutation: None,
            ran: Arc::new(AtomicUsize::new(0)),
        })];
        let error = run_all_checks_with_events(
            checks,
            Cache::with_dir(home.path().join("cache"), false),
            &config,
            &ledger,
            &governor,
            |event| {
                if matches!(event, CheckEvent::Completed { .. }) {
                    std::fs::write(root.path().join("source.txt"), "after last check\n").unwrap();
                    if cancel {
                        governor.cancel_with(crate::governor::CancelReason::Deadline {
                            budget: Duration::from_secs(60),
                        });
                    }
                }
            },
        )
        .await
        .expect_err("the completed event changed the caller checkout");
        if cancel {
            let evidence = error
                .downcast_ref::<ChecksInterrupted>()
                .expect("the deadline must retain the last completed check");
            assert!(evidence.caller_drift.is_some());
            assert_eq!(evidence.finished.len(), 1);
            assert_eq!(evidence.finished[0].name, "Done");
            assert!(evidence.interrupted.is_empty());
            assert!(evidence.not_started.is_empty());
        } else {
            assert!(is_caller_drift(&error));
            assert!(!crate::governor::is_cancellation(&error));
        }
    }
}

/// Two prview runs share the index lock under the prview home: each writes its
/// token into `index.jsonl.lock.v2` while it holds the kernel lock. Another
/// run taking the lock after this one released it (between two attempts of
/// this run, or after its publication) is not a change to the caller and must
/// not read as caller drift; the checkout itself is still watched.
#[test]
fn another_run_taking_the_shared_index_lock_is_not_caller_drift() {
    let (root, home, config) = fixture();
    let prview_home = home.path().join("prview-home");
    std::fs::create_dir_all(&prview_home).unwrap();
    let lock = prview_home.join("index.jsonl.lock");
    let guard = crate::checks::caller_integrity::CallerGuard::capture_sync(
        config.repo_root.clone(),
        home.path().join("diagnostics"),
    );
    let _scope = crate::owned_output::enter(Arc::clone(&guard), None);
    let v2 = prview_home.join("index.jsonl.lock.v2");

    drop(crate::storage::acquire_lock_at(&lock).expect("first acquisition"));
    // Another prview run takes the lock and leaves its own token.
    std::fs::write(&v2, format!("{}:{}:{}", 4242, u128::MAX, 1)).unwrap();
    guard
        .verify_sync("after-another-run-locked", None)
        .expect("another run's token is not caller drift");
    drop(crate::storage::acquire_lock_at(&lock).expect("this run locks again"));
    guard.verify_sync("after-second-acquisition", None).unwrap();

    // A change to the checkout itself is still caller drift.
    std::fs::write(root.path().join("source.txt"), "modified\n").unwrap();
    assert!(guard.verify_sync("after-source-edit", None).is_err());
}
