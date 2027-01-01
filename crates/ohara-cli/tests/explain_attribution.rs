//! `ohara explain` takes working-tree line numbers and must not name a
//! commit for lines that commit did not write.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    /// A repo at `repo/` with no commits.
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("repo")).unwrap();
        let fixture = Self { root };
        git(&fixture.repo(), &["init", "-q", "-b", "main"]);
        fixture
    }

    fn repo(&self) -> PathBuf {
        self.root.path().join("repo")
    }

    fn write(&self, content: &str) {
        std::fs::write(self.repo().join("lib.rs"), content).unwrap();
    }

    /// Commit `content` as `lib.rs` and return the commit's SHA.
    fn commit(&self, content: &str, message: &str) -> String {
        self.write(content);
        git(&self.repo(), &["add", "lib.rs"]);
        git(&self.repo(), &["commit", "-q", "-m", message]);
        git(&self.repo(), &["rev-parse", "HEAD"])
    }

    fn explain(&self, checkout: &Path, args: &[&str]) -> Value {
        let home = self.root.path().join("ohara-home");
        let out = Command::new(env!("CARGO_BIN_EXE_ohara"))
            .env("OHARA_HOME", home)
            .args(["--no-daemon", "explain", "lib.rs"])
            .args(args)
            .arg(checkout)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "explain failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=a", "-c", "user.email=a@a"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// `(commit_sha, blame_lines, provenance)` per hit, sorted by first line.
fn attribution(result: &Value) -> Vec<(String, Vec<u64>, String)> {
    let mut out: Vec<_> = result["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            let lines = hit["blame_lines"].as_array().unwrap();
            (
                hit["commit_sha"].as_str().unwrap().to_string(),
                lines.iter().map(|l| l.as_u64().unwrap()).collect(),
                hit["provenance"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    out.sort_by_key(|(_, lines, _): &(String, Vec<u64>, String)| lines.first().copied());
    out
}

fn exact(sha: &str, lines: &[u64]) -> (String, Vec<u64>, String) {
    (sha.to_string(), lines.to_vec(), "EXACT".to_string())
}

fn coverage(result: &Value) -> f64 {
    result["meta"]["blame_coverage"].as_f64().unwrap()
}

fn limitation(result: &Value) -> &str {
    result["meta"]["limitation"].as_str().unwrap_or_default()
}

#[test]
fn uncommitted_insertions_are_attributed_to_no_commit_and_shift_the_rest() {
    let f = Fixture::new();
    let first = f.commit("a\nb\n", "first");
    let second = f.commit("a\nb\nc\n", "second");
    f.write("x\ny\nz\na\nb\nc\n");

    let out = f.explain(&f.repo(), &["--lines", "1:6"]);

    assert_eq!(
        attribution(&out),
        [exact(&first, &[4, 5]), exact(&second, &[6])]
    );
    assert_eq!(out["meta"]["lines_queried"], json!([1, 6]));
    assert_eq!(out["meta"]["uncommitted_lines"], json!([[1, 3]]));
    assert!((coverage(&out) - 0.5).abs() < 1e-6);
    assert!(limitation(&out).contains("uncommitted"), "{out}");
}

#[test]
fn a_range_of_only_uncommitted_lines_has_no_hits() {
    let f = Fixture::new();
    f.commit("a\nb\n", "first");
    f.write("a\nb\nc\nd\n");

    let out = f.explain(&f.repo(), &["--lines", "3:4"]);

    assert_eq!(attribution(&out), []);
    assert_eq!(out["meta"]["uncommitted_lines"], json!([[3, 4]]));
    assert_eq!(coverage(&out), 0.0);
    assert!(limitation(&out).contains("uncommitted"), "{out}");
}

#[test]
fn deletions_and_staged_edits_keep_line_numbers_of_the_working_tree() {
    let f = Fixture::new();
    let first = f.commit("a\nb\nc\nd\n", "first");
    f.write("b\nC\nd\n");
    git(&f.repo(), &["add", "lib.rs"]);

    let out = f.explain(&f.repo(), &[]);

    assert_eq!(attribution(&out), [exact(&first, &[1, 3])]);
    assert_eq!(out["meta"]["uncommitted_lines"], json!([[2, 2]]));
}

#[test]
fn an_untracked_file_is_entirely_uncommitted() {
    let f = Fixture::new();
    f.commit("a\n", "first");
    std::fs::rename(f.repo().join("lib.rs"), f.repo().join("old.rs")).unwrap();
    git(&f.repo(), &["add", "-A"]);
    git(&f.repo(), &["commit", "-q", "-m", "move away"]);
    f.write("n\nm\n");

    let out = f.explain(&f.repo(), &[]);

    assert_eq!(attribution(&out), []);
    assert_eq!(out["meta"]["uncommitted_lines"], json!([[1, 2]]));
}

#[test]
fn a_file_deleted_from_the_working_tree_has_no_lines_to_explain() {
    let f = Fixture::new();
    f.commit("a\n", "first");
    std::fs::remove_file(f.repo().join("lib.rs")).unwrap();

    let out = f.explain(&f.repo(), &["--lines", "1:1"]);

    assert_eq!(attribution(&out), []);
    assert_eq!(coverage(&out), 0.0);
    assert!(limitation(&out).contains("no attributable lines"), "{out}");
}

#[test]
fn a_missing_trailing_newline_does_not_disturb_attribution() {
    let f = Fixture::new();
    let first = f.commit("a\nb", "first");

    let out = f.explain(&f.repo(), &[]);
    assert_eq!(attribution(&out), [exact(&first, &[1, 2])]);

    f.write("x\na\nb");
    let out = f.explain(&f.repo(), &[]);
    assert_eq!(attribution(&out), [exact(&first, &[2, 3])]);
}

#[test]
fn an_untouched_crlf_checkout_is_not_uncommitted() {
    let f = Fixture::new();
    git(&f.repo(), &["config", "core.autocrlf", "true"]);
    let first = f.commit("a\r\nb\r\n", "first");
    std::fs::remove_file(f.repo().join("lib.rs")).unwrap();
    git(&f.repo(), &["checkout", "-q", "lib.rs"]);

    let out = f.explain(&f.repo(), &[]);
    assert_eq!(attribution(&out), [exact(&first, &[1, 2])]);

    f.write("x\r\na\r\nb\r\n");
    let out = f.explain(&f.repo(), &[]);
    assert_eq!(attribution(&out), [exact(&first, &[2, 3])]);
    assert_eq!(out["meta"]["uncommitted_lines"], json!([[1, 1]]));
}

#[test]
fn a_file_committed_with_crlf_is_not_uncommitted() {
    let f = Fixture::new();
    let first = f.commit("a\r\nb\r\n", "first");
    git(&f.repo(), &["config", "core.autocrlf", "true"]);

    let out = f.explain(&f.repo(), &[]);

    assert_eq!(attribution(&out), [exact(&first, &[1, 2])]);
}

#[test]
fn k_truncation_is_reported_with_the_total() {
    let f = Fixture::new();
    f.commit("a\n", "first");
    f.commit("a\nb\n", "second");
    f.commit("a\nb\nc\n", "third");

    let out = f.explain(&f.repo(), &["-k", "2"]);

    assert_eq!(out["hits"].as_array().unwrap().len(), 2);
    assert_eq!(out["meta"]["commits_unique"], 2);
    assert_eq!(out["meta"]["commits_total"], 3);
    assert!(limitation(&out).contains("2 of 3 commits"), "{out}");
}

/// A `--depth 2` clone of three commits: line 1 was written by a commit the
/// clone does not have and is blamed on the boundary commit instead.
fn shallow_clone() -> (Fixture, PathBuf, String, String) {
    let f = Fixture::new();
    f.commit("a\n", "first");
    let second = f.commit("a\nb\n", "second");
    let third = f.commit("a\nb\nc\n", "third");
    let url = format!("file://{}", f.repo().display());
    git(
        f.root.path(),
        &["clone", "-q", "--depth", "2", &url, "clone"],
    );
    let clone = f.root.path().join("clone");
    (f, clone, second, third)
}

fn assert_boundary_is_not_exact(out: &Value, second: &str, third: &str) {
    assert_eq!(
        attribution(out),
        [
            (second.to_string(), vec![1, 2], "INFERRED".to_string()),
            exact(third, &[3]),
        ]
    );
    assert!(limitation(out).contains("git fetch --unshallow"), "{out}");
}

#[test]
fn shallow_boundary_lines_are_not_exact_until_unshallowed() {
    let (f, clone, second, third) = shallow_clone();

    assert_boundary_is_not_exact(&f.explain(&clone, &[]), &second, &third);

    git(&clone, &["fetch", "-q", "--unshallow"]);
    let out = f.explain(&clone, &[]);
    assert_eq!(out["hits"].as_array().unwrap().len(), 3, "{out}");
    assert!(limitation(&out).is_empty() || !limitation(&out).contains("shallow"));
}

#[test]
fn linked_worktree_of_a_shallow_clone_reports_the_boundary() {
    let (f, clone, second, third) = shallow_clone();
    let linked = f.root.path().join("linked");
    git(
        &clone,
        &["worktree", "add", "-q", linked.to_str().unwrap(), "HEAD"],
    );

    assert_boundary_is_not_exact(&f.explain(&linked, &[]), &second, &third);
}

// MCP `explain_change` reports index status too, which counts commits.
#[test]
fn index_status_works_in_a_linked_worktree_of_a_shallow_clone() {
    let (f, clone, _, _) = shallow_clone();
    let linked = f.root.path().join("linked");
    git(
        &clone,
        &["worktree", "add", "-q", linked.to_str().unwrap(), "HEAD"],
    );

    let out = Command::new(env!("CARGO_BIN_EXE_ohara"))
        .env("OHARA_HOME", f.root.path().join("ohara-home"))
        .args(["--no-daemon", "status"])
        .arg(&linked)
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_real_root_commit_stays_exact() {
    let f = Fixture::new();
    let first = f.commit("a\n", "first");
    // A depth that reaches the root may still list it in `.git/shallow`.
    let url = format!("file://{}", f.repo().display());
    git(
        f.root.path(),
        &["clone", "-q", "--depth", "1", &url, "clone"],
    );

    for checkout in [f.repo(), f.root.path().join("clone")] {
        let out = f.explain(&checkout, &[]);
        assert_eq!(attribution(&out), [exact(&first, &[1])]);
        assert!(limitation(&out).is_empty() || !limitation(&out).contains("shallow"));
    }
}
