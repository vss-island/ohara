//! Git-side scaling bench: how the history operations behind indexing,
//! status and queries cost out on a repository with a long history.
//! Operator-run; not in CI. Needs no models and writes nothing.
//!
//! ```sh
//! OHARA_PERF_REPO=/path/to/repo cargo test -p ohara-perf-tests --release -- \
//!     --ignored git_history_scaling --nocapture
//! ```
//!
//! Prints one `perf::git_history_scaling` line per operation.

use ohara_core::indexer::CommitSource;
use ohara_core::query::CommitsBehind;
use ohara_core::{CommitSha, CommitVisibility};
use ohara_git::{GitCommitSource, GitCommitsBehind, GitVisibility, RepoIdentity};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

/// Distinct commits a visibility-filtered query typically asks about.
const VISIBILITY_COMMITS: usize = 200;
/// Commits whose diffs are extracted.
const DIFF_COMMITS: usize = 2_000;
const DIFF_WORKERS: usize = 4;

fn report(operation: &str, start: Instant, detail: &str) {
    eprintln!(
        "perf::git_history_scaling op={operation} ms={:.1} {detail}",
        start.elapsed().as_secs_f64() * 1000.0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "perf bench — needs OHARA_PERF_REPO; opt in via --ignored git_history_scaling"]
async fn git_history_scaling() {
    let repo = PathBuf::from(
        std::env::var("OHARA_PERF_REPO").expect("set OHARA_PERF_REPO to a git repository"),
    );

    let start = Instant::now();
    RepoIdentity::resolve(&repo).expect("resolve identity");
    report("resolve_identity", start, "");

    let source = Arc::new(GitCommitSource::open(&repo).expect("open source"));
    let start = Instant::now();
    let commits = source.list_commits(None).await.expect("list commits");
    report(
        "list_commits_full",
        start,
        &format!("commits={}", commits.len()),
    );

    let head = commits
        .last()
        .expect("non-empty history")
        .commit_sha
        .clone();
    let behind = GitCommitsBehind::open(&repo).expect("open behind");
    for (label, hide) in [
        ("count_behind_up_to_date", vec![head.clone()]),
        ("count_behind_unindexed", vec![]),
    ] {
        let start = Instant::now();
        let count = behind.count_hiding(&hide).await.expect("count");
        report(label, start, &format!("count={count}"));
    }

    let start = Instant::now();
    let new = source
        .list_commits_from_hiding(&head, std::slice::from_ref(&head))
        .await
        .expect("incremental walk");
    report(
        "list_commits_noop",
        start,
        &format!("commits={}", new.len()),
    );

    // Evenly spread over history, as query hits are.
    let step = (commits.len() / VISIBILITY_COMMITS).max(1);
    let asked: Vec<CommitSha> = commits
        .iter()
        .step_by(step)
        .map(|c| CommitSha::parse(&c.commit_sha).expect("sha"))
        .collect();
    let oracle = GitVisibility::open(&repo).expect("open oracle");
    let head = CommitSha::parse(&head).expect("sha");
    let start = Instant::now();
    let seen = oracle.visible(&head, &asked).await.expect("visible");
    assert!(
        seen.iter().all(|v| *v),
        "every commit is an ancestor of HEAD"
    );
    report("visible", start, &format!("asked={}", asked.len()));

    // An old checkout, as on a release branch: most hits are newer than it.
    let old_head = &asked[asked.len() / 5];
    for count in [1, 5, 20, asked.len()] {
        let newest = &asked[asked.len() - count..];
        let start = Instant::now();
        let seen = oracle.visible(old_head, newest).await.expect("visible");
        let hidden = seen.iter().filter(|v| !**v).count();
        report(
            "visible_from_old_head",
            start,
            &format!("asked={count} hidden={hidden}"),
        );
    }

    let step = (commits.len() / DIFF_COMMITS).max(1);
    let shas: Vec<String> = commits
        .iter()
        .step_by(step)
        .map(|c| c.commit_sha.clone())
        .collect();
    for workers in [1, DIFF_WORKERS] {
        let start = Instant::now();
        let tasks: Vec<_> = (0..workers)
            .map(|worker| {
                let source = source.clone();
                let mine: Vec<String> =
                    shas.iter().skip(worker).step_by(workers).cloned().collect();
                tokio::spawn(async move {
                    let mut hunks = 0usize;
                    for sha in mine {
                        hunks += source.hunks_for_commit(&sha).await.expect("hunks").len();
                    }
                    hunks
                })
            })
            .collect();
        let mut hunks = 0usize;
        for task in tasks {
            hunks += task.await.expect("diff worker");
        }
        report(
            "extract_diffs",
            start,
            &format!("workers={workers} commits={} hunks={hunks}", shas.len()),
        );
    }
}
