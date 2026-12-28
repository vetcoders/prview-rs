//! Public-output contract of the compact review summary, the loop evidence cap
//! and the provenance additions. Every assertion reads a generated pack, so the
//! tests hold for any internal shape of the generators.

mod support;

use prview::git::git_cmd;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const HITS_POINTER: &str = "regression.perf.clone_collect_hits";
const HIT_CAP: usize = 50;

struct Fixture {
    root: TempDir,
    environment: support::ContractEnvironment,
}

impl Fixture {
    /// A repository on `topic`, still level with `main`. It has no package
    /// manifest: context tools would write a lockfile into the live checkout.
    fn new(base_files: &[(&str, String)]) -> Self {
        let fixture = Self {
            root: tempfile::tempdir().unwrap(),
            environment: support::ContractEnvironment::new(),
        };
        fs::create_dir(fixture.repo()).unwrap();
        fixture.git(&["init", "-q"]);
        fixture.git(&["config", "user.name", "Fixture"]);
        fixture.git(&["config", "user.email", "fixture@example.invalid"]);
        fixture.git(&["config", "commit.gpgsign", "false"]);
        fixture.commit("base", &[("README.md", "base\n".to_owned())]);
        fixture.git(&["branch", "-M", "main"]);
        if !base_files.is_empty() {
            fixture.commit("base files", base_files);
        }
        fixture.git(&["checkout", "-q", "-b", "topic"]);
        fixture
    }

    fn repo(&self) -> PathBuf {
        self.root.path().join("repo")
    }

    fn git(&self, args: &[&str]) {
        let output = git_cmd()
            .current_dir(self.repo())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.repo().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn commit(&self, message: &str, files: &[(&str, String)]) {
        for (path, content) in files {
            self.write(path, content);
        }
        self.git(&["add", "."]);
        self.git(&["commit", "-q", "-m", message]);
    }

    /// Each pack gets its own parent directory: runs must not share `latest`.
    fn review(&self, name: &str, args: &[&str]) -> Pack {
        let dir = self.root.path().join(name).join("pack");
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        let output = self
            .environment
            .command()
            .current_dir(self.repo())
            .args(args)
            .args([
                "--profile",
                "generic",
                "--quick",
                "--json",
                "--quiet",
                "--no-heuristics",
                "--no-fetch",
                "--no-cache",
                "--no-zip",
                "--no-dashboard",
                "--output-dir",
            ])
            .arg(&dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Pack { dir }
    }
}

struct Pack {
    dir: PathBuf,
}

impl Pack {
    fn text(&self, path: &str) -> String {
        fs::read_to_string(self.dir.join(path)).unwrap()
    }

    fn json(&self, path: &str) -> Value {
        serde_json::from_str(&self.text(path)).unwrap()
    }

    fn loop_hits(&self) -> Vec<Value> {
        self.json("report.json")["regression"]["perf"]["clone_collect_hits"]
            .as_array()
            .expect("report.json lists the loop hits")
            .clone()
    }

    /// Loop hits as `PR_REVIEW.md` lists them, in reading order.
    fn listed_hits(&self) -> Vec<String> {
        self.text("PR_REVIEW.md")
            .lines()
            .filter(|line| line.contains("[production]") || line.contains("[test]"))
            .map(str::to_owned)
            .collect()
    }

    fn omission_lines(&self) -> Vec<String> {
        self.text("PR_REVIEW.md")
            .lines()
            .filter(|line| line.contains(HITS_POINTER))
            .map(str::to_owned)
            .collect()
    }
}

/// `number` as a whole number, never as a part of a longer one.
fn has_number(text: &str, number: u64) -> bool {
    let number = number.to_string();
    text.split(|c: char| !c.is_ascii_digit())
        .any(|token| token == number)
}

fn lines(prefix: &str, count: usize) -> String {
    (0..count).map(|i| format!("{prefix} {i}\n")).collect()
}

/// One loop with one clone on each line; the callee name identifies the hit.
fn loop_clones(callee: &str, count: usize) -> String {
    (0..count)
        .map(|i| format!("for x in xs {{ {callee}_{i:03}(x.clone()); }}\n"))
        .collect()
}

fn assert_hits_in_order(listed: &[String], expected: &[String]) {
    assert_eq!(listed.len(), expected.len(), "{listed:#?}");
    for (line, callee) in listed.iter().zip(expected) {
        assert!(line.contains(callee), "expected {callee} in {line}");
    }
}

fn callees(callee: &str, count: usize) -> Vec<String> {
    (0..count).map(|i| format!("{callee}_{i:03}(")).collect()
}

/// The `## Review` section without its heading.
fn review_section(summary: &str) -> String {
    let mut rest = summary.lines().skip_while(|line| *line != "## Review");
    assert!(
        rest.next().is_some(),
        "summary has no ## Review:\n{summary}"
    );
    rest.take_while(|line| !line.starts_with("## "))
        .map(|line| format!("{line}\n"))
        .collect()
}

#[test]
fn review_summary_states_the_essentials_and_repeats_nothing_from_pr_review() {
    // Path order is the reverse of size order, and every file stays below the
    // 80-line hotspot threshold of PR_REVIEW.md.
    let fixture = Fixture::new(&[("d_mid.txt", lines("old", 30))]);
    fixture.commit(
        "fixture subject alpha",
        &[
            ("a_small.txt", lines("a", 1)),
            ("b_tiny.txt", lines("b", 2)),
        ],
    );
    fixture.commit(
        "fixture subject beta",
        &[
            ("c_third.txt", lines("c", 50)),
            ("e_big.txt", lines("e", 70)),
        ],
    );
    fixture.commit("fixture subject gamma", &[("d_mid.txt", lines("new", 30))]);
    fixture.commit(
        "fixture subject delta",
        &[("zsrc/hot.rs", loop_clones("planted", 3))],
    );
    let pack = fixture.review(
        "summary",
        &[
            "topic",
            "main",
            "--local-only",
            "--pr-url",
            "https://github.com/example/fixture/pull/731",
        ],
    );
    let report = pack.json("report.json");
    let summary = pack.text("REVIEW_SUMMARY.md");
    let review = pack.text("PR_REVIEW.md");
    let section = review_section(&summary);

    let pr_label = report["meta"]["pr_display"].as_str().unwrap();
    assert!(pr_label.contains("/pull/731"), "{pr_label}");
    assert!(section.contains(pr_label), "{section}");
    let risk = report["quality"]["risk_heatmap"]["summary"]
        .as_str()
        .unwrap();
    assert!(
        section
            .lines()
            .any(|line| line.to_lowercase().contains("risk") && line.contains(risk)),
        "{section}"
    );
    for (word, field, expected) in [("commit", "commits", 4), ("file", "files_changed", 6)] {
        assert_eq!(report["diff"]["stats"][field], expected);
        assert!(
            section
                .lines()
                .any(|line| line.to_lowercase().contains(word) && has_number(line, expected)),
            "{field} missing from:\n{section}"
        );
    }

    let largest = report["regression"]["diff"]["top_hotspots"]
        .as_array()
        .unwrap();
    assert_eq!(largest.len(), 6);
    let mut previous = 0;
    for (entry, (path, churn)) in
        largest
            .iter()
            .zip([("e_big.txt", 70), ("d_mid.txt", 60), ("c_third.txt", 50)])
    {
        assert_eq!(entry["file"], path);
        assert_eq!(entry["churn"], churn);
        let position = section
            .find(path)
            .unwrap_or_else(|| panic!("{path} missing from:\n{section}"));
        assert!(position >= previous, "order of report.json:\n{section}");
        previous = position;
        let line = section.lines().find(|line| line.contains(path)).unwrap();
        let additions = entry["additions"].as_u64().unwrap();
        let deletions = entry["deletions"].as_u64().unwrap();
        assert!(
            has_number(line, churn) || (has_number(line, additions) && has_number(line, deletions)),
            "{path} has no line count: {line}"
        );
    }
    assert_eq!(
        section
            .lines()
            .filter(|line| line.contains("PR_REVIEW.md"))
            .count(),
        1,
        "{section}"
    );

    // Planted content that belongs to PR_REVIEW.md alone.
    for planted in [
        "a_small.txt",
        "b_tiny.txt",
        "zsrc/hot.rs",
        "planted_000",
        "fixture subject alpha",
        "| Check | Status |",
        "- [ ] Manually tested",
    ] {
        assert!(review.contains(planted), "fixture lost {planted}");
        assert!(
            !summary.contains(planted),
            "summary repeats {planted}:\n{summary}"
        );
    }
    assert!(
        review
            .lines()
            .filter(|line| line.starts_with("## "))
            .count()
            > 5,
        "{review}"
    );
    for line in review
        .lines()
        .filter(|line| line.starts_with('#') || line.starts_with("- "))
    {
        assert!(
            !summary.lines().any(|other| other == line),
            "summary repeats {line:?}"
        );
    }
    assert_eq!(
        summary.matches("Automatic merge:").count(),
        1,
        "the gate readout belongs to the Gate Decision section only:\n{summary}"
    );
}

#[test]
fn summary_handles_backticks_in_file_names() {
    let fixture = Fixture::new(&[]);
    let path = "src/file``name.rs";
    fixture.commit(
        "change",
        &[(path, lines("line", 90)), ("one.txt", lines("one", 1))],
    );
    let pack = fixture.review("backticks", &["topic", "main", "--local-only"]);
    let summary = pack.text("REVIEW_SUMMARY.md");
    assert!(summary.contains("`one.txt` (1 changed line)"));
    assert!(summary.contains("(90 changed lines)"));
    for surface in ["PR_REVIEW.md", "REVIEW_SUMMARY.md"] {
        assert!(
            pack.text(surface).contains("```src/file``name.rs```"),
            "{surface}"
        );
    }
}

#[test]
fn loop_evidence_lists_fifty_hits_without_an_omission_line() {
    let fixture = Fixture::new(&[]);
    fixture.commit("hits", &[("zsrc/hot.rs", loop_clones("keep", HIT_CAP))]);
    let pack = fixture.review("fifty", &["topic", "main", "--local-only"]);

    assert_eq!(pack.loop_hits().len(), HIT_CAP);
    assert_hits_in_order(&pack.listed_hits(), &callees("keep", HIT_CAP));
    assert!(pack.omission_lines().is_empty());
}

#[test]
fn loop_evidence_leaves_out_the_fifty_first_hit_and_says_so_once() {
    let fixture = Fixture::new(&[]);
    fixture.commit("hits", &[("zsrc/hot.rs", loop_clones("keep", HIT_CAP + 1))]);
    let pack = fixture.review("fifty-one", &["topic", "main", "--local-only"]);

    assert_eq!(
        pack.loop_hits().len(),
        HIT_CAP + 1,
        "report.json is complete"
    );
    assert_hits_in_order(&pack.listed_hits(), &callees("keep", HIT_CAP));
    let omission = pack.omission_lines();
    assert_eq!(omission.len(), 1, "{omission:?}");
    assert!(omission[0].contains("report.json"), "{omission:?}");
    assert!(has_number(&omission[0], 1), "{omission:?}");
}

#[test]
fn loop_evidence_puts_production_before_earlier_test_hits() {
    let fixture = Fixture::new(&[]);
    fixture.commit(
        "hits",
        &[
            ("tests/early.rs", loop_clones("probe", 5)),
            ("zsrc/hot.rs", loop_clones("keep", 48)),
        ],
    );
    let pack = fixture.review("order", &["topic", "main", "--local-only"]);

    let hits = pack.loop_hits();
    assert_eq!(hits.len(), 53);
    for (index, hit) in hits.iter().enumerate() {
        assert_eq!(
            hit["test_context"],
            index < 5,
            "report.json keeps the input order: {hit}"
        );
    }
    let mut expected = callees("keep", 48);
    expected.extend(callees("probe", 2));
    let listed = pack.listed_hits();
    assert_hits_in_order(&listed, &expected);
    assert!(listed[47].contains("[production]"), "{}", listed[47]);
    assert!(listed[48].contains("[test]"), "{}", listed[48]);
    let omission = pack.omission_lines();
    assert_eq!(omission.len(), 1, "{omission:?}");
    assert!(has_number(&omission[0], 3), "{omission:?}");
}

#[test]
fn loop_evidence_merges_only_hits_with_equal_file_line_and_snippet() {
    // Line 1: clone and collect share one snippet. Lines 2 and 3: the same text
    // on two lines. Line 4: the snippet of the second match starts later.
    let filler = "x".repeat(80);
    let source = format!(
        "for x in xs {{ both(x.clone(), x.iter().collect()); }}\n\
         for x in xs {{ same(x.clone()); }}\n\
         for x in xs {{ same(x.clone()); }}\n\
         for x in xs {{ far(x.clone(), \"{filler}\", x.iter().collect()); }}\n"
    );
    let fixture = Fixture::new(&[]);
    fixture.commit("hits", &[("zsrc/hot.rs", source)]);
    let pack = fixture.review("merge", &["topic", "main", "--local-only"]);

    let hits = pack.loop_hits();
    let json_lines: Vec<_> = hits
        .iter()
        .map(|hit| hit["new_line"].as_u64().unwrap())
        .collect();
    assert_eq!(json_lines, [1, 1, 2, 3, 4, 4], "report.json keeps both");
    assert_eq!(hits[0]["snippet"], hits[1]["snippet"]);
    assert_ne!(hits[4]["snippet"], hits[5]["snippet"]);

    let listed = pack.listed_hits();
    for (line, count) in [(1, 1), (2, 1), (3, 1), (4, 2)] {
        let location = format!("zsrc/hot.rs:{line}");
        assert_eq!(
            listed.iter().filter(|hit| hit.contains(&location)).count(),
            count,
            "{location}: {listed:#?}"
        );
    }
    assert_eq!(listed.len(), 5);
}

#[test]
fn loop_evidence_cap_counts_a_merged_line_once() {
    let mut source = loop_clones("keep", HIT_CAP - 1);
    source.push_str("for x in xs { both(x.clone(), x.iter().collect()); }\n");
    let fixture = Fixture::new(&[]);
    fixture.commit("hits", &[("zsrc/hot.rs", source)]);
    let pack = fixture.review("merged-cap", &["topic", "main", "--local-only"]);

    assert_eq!(pack.loop_hits().len(), HIT_CAP + 1);
    let listed = pack.listed_hits();
    assert_eq!(listed.len(), HIT_CAP, "{listed:#?}");
    assert!(listed[HIT_CAP - 1].contains("both("));
    assert!(
        pack.omission_lines().is_empty(),
        "nothing was left out: every distinct hit is listed"
    );
}

#[test]
fn serde_attributes_near_a_loop_are_not_clone_or_collect_hits() {
    let attributes = r#"    for x in xs {
        #[derive(serde::Serialize)]
        struct Row {
            #[serde(skip_serializing_if = "Vec::is_empty")]
            items: Vec<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            note: Option<String>,
        }
"#;
    let quiet = format!("fn quiet() {{\n{attributes}    }}\n}}\n");
    let real = format!("fn real() {{\n{attributes}        keep(x.clone());\n    }}\n}}\n");
    let fixture = Fixture::new(&[]);
    fixture.commit(
        "attributes",
        &[("zsrc/quiet.rs", quiet), ("zsrc/real.rs", real)],
    );
    let pack = fixture.review("serde", &["topic", "main", "--local-only"]);

    // The one real clone proves that the loop beside the attributes was seen.
    let hits = pack.loop_hits();
    assert_eq!(hits.len(), 1, "{hits:#?}");
    assert_eq!(hits[0]["file"], "zsrc/real.rs");
    assert_eq!(hits[0]["snippet"], "keep(x.clone());");
    let listed = pack.listed_hits();
    assert_eq!(listed.len(), 1, "{listed:#?}");
    let perf = &pack.json("report.json")["regression"]["perf"];
    assert_eq!(perf["clone_collect_in_loop_count"], 1);
    assert!(
        !perf["suspected_files"].to_string().contains("quiet.rs"),
        "{perf}"
    );
}

/// `operator_worktree` of a pack, after checking that the new field did not
/// displace the existing ones, and the tree states the checks recorded.
fn operator_worktree(pack: &Pack) -> (Value, Vec<String>) {
    let provenance = pack.json("00_summary/PROVENANCE.json");
    assert_eq!(provenance["schema_version"], "2.0");
    let worktree = provenance["operator_worktree"].clone();
    assert!(worktree["clean"].is_boolean(), "{worktree}");
    assert!(worktree["status_digest"].is_string(), "{worktree}");
    let states: Vec<_> = provenance["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["tree_state"].as_str())
        .map(str::to_owned)
        .collect();
    assert!(!states.is_empty(), "no check read a tree: {provenance}");
    (worktree, states)
}

#[test]
fn provenance_says_when_the_operator_checkout_was_analysed() {
    let fixture = Fixture::new(&[]);
    fixture.commit("change", &[("module.py", "ANSWER = 42\n".to_owned())]);
    fixture.write("module.py", "ANSWER = 43\n");

    // No target: the ordinary local review reads the live checkout.
    let (worktree, states) = operator_worktree(&fixture.review("ambient", &[]));
    assert_eq!(worktree["clean"], false);
    assert!(
        states.iter().all(|state| state.starts_with("local-")),
        "{states:?}"
    );
    assert_eq!(worktree["used_for_analysis"], true, "{worktree}");
}

#[test]
fn provenance_says_when_a_separate_tree_was_analysed() {
    let fixture = Fixture::new(&[]);
    fixture.commit("change", &[("module.py", "ANSWER = 42\n".to_owned())]);
    fixture.git(&["update-ref", "refs/remotes/origin/main", "main"]);
    fixture.git(&["update-ref", "refs/remotes/origin/topic", "topic"]);

    // HEAD is the reviewed commit and the checkout is clean, so neither equal
    // commits nor `clean` can stand in for the answer.
    for (name, args) in [
        ("remote-only", ["topic", "main", "--remote-only"]),
        ("remote", ["topic", "main", "--remote"]),
        ("explicit-target", ["topic", "main", "--local-only"]),
    ] {
        let (worktree, states) = operator_worktree(&fixture.review(name, &args));
        assert_eq!(worktree["clean"], true, "{name}");
        assert!(
            states.iter().all(|state| state.starts_with("snapshot")),
            "{name}: {states:?}"
        );
        assert_eq!(worktree["used_for_analysis"], false, "{name}: {worktree}");
    }

    // An explicit target that is not checked out.
    fixture.git(&["checkout", "-q", "main"]);
    let (worktree, _) =
        operator_worktree(&fixture.review("off-head", &["topic", "main", "--local-only"]));
    assert_eq!(worktree["used_for_analysis"], false, "{worktree}");
}

/// `gh` is a local shim, so no request leaves the fixture.
#[cfg(unix)]
#[test]
fn provenance_says_a_pull_request_did_not_use_the_operator_checkout() {
    let fixture = Fixture::new(&[]);
    fixture.commit("change", &[("module.py", "ANSWER = 42\n".to_owned())]);
    fixture.git(&["update-ref", "refs/remotes/origin/main", "main"]);
    fixture.git(&["update-ref", "refs/remotes/origin/topic", "topic"]);
    let sha = |name: &str| {
        let output = git_cmd()
            .current_dir(fixture.repo())
            .args(["rev-parse", name])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let info = serde_json::json!({
        "headRefName": "topic",
        "baseRefName": "main",
        "headRefOid": sha("topic"),
        "baseRefOid": sha("main"),
        "url": "https://github.com/example/fixture/pull/7",
    });
    // A child writes the shim: a write descriptor of this process could leak
    // into a parallel test's fork and make the exec fail with ETXTBSY.
    let status = std::process::Command::new("sh")
        .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "sh"])
        .arg(fixture.environment.scanner_path().with_file_name("gh"))
        .arg(format!("#!/bin/sh\nprintf '%s\\n' '{info}'\n"))
        .status()
        .unwrap();
    assert!(status.success());

    let pack = fixture.review("pull-request", &["--pr", "7"]);
    assert_eq!(pack.json("report.json")["meta"]["pr"]["number"], 7);
    let (worktree, _) = operator_worktree(&pack);
    assert_eq!(worktree["used_for_analysis"], false, "{worktree}");
}

fn markdown_files(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect()
}

/// An ordinary `cargo test` is unstamped and takes the unknown arm; a build with
/// `PRVIEW_SOURCE_SHA` takes the known one. `tools/bounded_runtime_acceptance.py`
/// checks the known case against the stamped release binary in CI.
#[test]
fn unknown_generator_sha_has_a_reason_and_a_known_one_does_not() {
    let fixture = Fixture::new(&[]);
    fixture.commit("change", &[("notes.txt", "change\n".to_owned())]);
    let pack = fixture.review("generator", &["topic", "main", "--local-only"]);
    let tool = pack.json("report.json")["meta"]["tool"].clone();
    let runner = pack.json("00_summary/RUN.json")["runner"].clone();
    let embedded = env!("PRVIEW_BUILD_SOURCE_SHA");

    let narrative = pack.text("PR_REVIEW.md");
    let system = pack.text("00_summary/system_meta.txt");
    assert!(narrative.contains(&format!("Generator git_sha: `{embedded}`")));
    assert!(system.contains(&format!("generator_git_sha: {embedded}\n")));
    if let Some(reason) = tool["git_sha_unavailable_reason"].as_str() {
        assert!(narrative.contains(reason));
        assert!(system.contains(&format!("generator_git_sha_unavailable_reason: {reason}")));
    } else {
        assert!(!system.contains("generator_git_sha_unavailable_reason:"));
    }

    for identity in [&tool, &runner] {
        assert_eq!(identity["git_sha"], embedded);
        let reason = identity.get("git_sha_unavailable_reason");
        if embedded != "unknown" {
            assert!(reason.is_none(), "absent, not null: {identity}");
            continue;
        }
        let reason = reason
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("no reason beside an unknown SHA: {identity}"));
        assert!(
            reason.split_whitespace().count() >= 3 && !reason.contains('\n'),
            "a short plain sentence, not a code: {reason:?}"
        );
    }
    assert_eq!(
        tool.get("git_sha_unavailable_reason"),
        runner.get("git_sha_unavailable_reason")
    );

    if let Some(reason) = tool["git_sha_unavailable_reason"].as_str() {
        for path in markdown_files(&pack.dir)
            .into_iter()
            .chain(markdown_files(&pack.dir.join("00_summary")))
        {
            let text = fs::read_to_string(&path).unwrap();
            let shows_unknown = text
                .lines()
                .any(|line| line.contains("git_sha") && line.contains("unknown"));
            assert!(
                !shows_unknown || text.contains(reason),
                "{} shows an unknown SHA without its reason",
                path.display()
            );
        }
    }
}

#[test]
fn portable_review_html_carries_the_full_review() {
    let fixture = Fixture::new(&[]);
    fixture.commit(
        "fixture subject portable",
        &[("zsrc/hot.rs", loop_clones("planted", 3))],
    );
    let pack = fixture.review("portable", &["topic", "main", "--local-only"]);
    let html = pack.text("review.html");

    let (before, after) = html
        .split_once("<summary>Full Review</summary>")
        .expect("review.html has a Full Review section");
    assert!(before.contains("<summary>Review Summary</summary>"));
    assert!(
        before.trim_end().ends_with("<details>"),
        "the section starts collapsed"
    );
    let (full_review, _) = after
        .split_once("<summary>Merge Gate</summary>")
        .expect("the other sections follow");
    for planted in ["fixture subject portable", "planted_000", "planted_002"] {
        assert!(
            pack.text("PR_REVIEW.md").contains(planted),
            "fixture lost {planted}"
        );
        assert!(
            full_review.contains(planted),
            "Full Review lost {planted}:\n{full_review}"
        );
    }
    assert!(!pack.text("REVIEW_SUMMARY.md").contains("planted_000"));
}

#[test]
fn summary_and_review_count_the_same_commits_with_several_bases() {
    // `topic` is two commits ahead of `main` and three ahead of `older`.
    let fixture = Fixture::new(&[("base.txt", lines("base", 3))]);
    fixture.git(&["branch", "older", "main~1"]);
    fixture.commit("first", &[("one.txt", lines("one", 1))]);
    fixture.commit("second", &[("two.txt", lines("two", 1))]);
    let pack = fixture.review("bases", &["topic", "main", "older", "--local-only"]);

    let bases = pack.json("00_summary/RUN.json").to_string();
    assert!(bases.contains("older"), "both bases are analysed: {bases}");
    let review = pack.text("PR_REVIEW.md");
    let row = review
        .lines()
        .find(|line| line.starts_with("| Commits |"))
        .expect("PR_REVIEW.md counts commits");
    assert!(has_number(row, 2), "{row}");
    let section = review_section(&pack.text("REVIEW_SUMMARY.md"));
    let line = section
        .lines()
        .find(|line| line.starts_with("Commits:"))
        .expect("the summary counts commits");
    assert!(
        line.starts_with("Commits: 2 "),
        "the first base has two commits, both bases together have five: {line}"
    );
}
