//! Index-write scaling microbench: how the cost of storing one commit
//! grows with the size of the index. Operator-run; not in CI.
//!
//! `put_commit_with_hunks` clears any earlier rows for the commit before
//! inserting. The FTS5 key columns are `UNINDEXED`, so each of those
//! deletes scans its whole table; run for every *new* commit, that makes
//! a full index pass quadratic. The cost per commit must stay flat.
//!
//! ```sh
//! cargo test -p ohara-perf-tests --release -- \
//!     --ignored storage_write_scaling --nocapture
//! ```
//!
//! Prints one `perf::storage_write_scaling` line per window of commits.

use ohara_core::storage::{CommitRecord, HunkRecord, StorageWrite};
use ohara_core::types::{ChangeKind, CommitMeta, Hunk, RepoId};
use ohara_storage::SqliteStorage;
use std::time::Instant;

const COMMITS: usize = 3_000;
const HUNKS_PER_COMMIT: usize = 5;
const WINDOW: usize = 500;
/// Lines per synthetic diff; about 1.5 KiB of text.
const DIFF_LINES: usize = 40;

fn sha(commit: usize) -> String {
    format!("{commit:040x}")
}

fn embedding(seed: usize) -> Vec<f32> {
    (0..384)
        .map(|i| ((seed * 31 + i * 7) % 97) as f32 / 97.0)
        .collect()
}

fn commit_record(commit: usize) -> CommitRecord {
    CommitRecord {
        meta: CommitMeta {
            commit_sha: sha(commit),
            parent_sha: None,
            is_merge: false,
            author: Some("perf".into()),
            ts: 1_700_000_000 + commit as i64,
            message: format!("change number {commit} in module {}", commit % 50),
        },
        message_emb: embedding(commit),
        ulid: String::new(),
    }
}

fn hunk_records(commit: usize) -> Vec<HunkRecord> {
    (0..HUNKS_PER_COMMIT)
        .map(|hunk| {
            let diff_text = (0..DIFF_LINES)
                .map(|line| format!("+    let value_{line} = call_{}({hunk});\n", commit % 997))
                .collect();
            HunkRecord::legacy(
                Hunk {
                    commit_sha: sha(commit),
                    file_path: format!("src/module_{}/file_{hunk}.rs", commit % 50),
                    language: Some("rust".into()),
                    change_kind: ChangeKind::Modified,
                    diff_text,
                },
                embedding(commit * HUNKS_PER_COMMIT + hunk),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "perf microbench — opt in via --ignored storage_write_scaling --nocapture"]
async fn storage_write_scaling() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(dir.path().join("perf.sqlite"))
        .await
        .expect("open SqliteStorage");
    let repo_id = RepoId::from_parts("perf", "/perf/repo");
    storage
        .open_repo(&repo_id, "/perf/repo", "perf")
        .await
        .expect("open_repo");

    let total = Instant::now();
    for window_start in (0..COMMITS).step_by(WINDOW) {
        let start = Instant::now();
        for commit in window_start..window_start + WINDOW {
            storage
                .put_commit_with_hunks(&repo_id, &commit_record(commit), &hunk_records(commit))
                .await
                .expect("put_commit_with_hunks");
        }
        let per_commit_us = start.elapsed().as_micros() / WINDOW as u128;
        eprintln!(
            "perf::storage_write_scaling hunks_before={} per_commit_us={per_commit_us}",
            window_start * HUNKS_PER_COMMIT
        );
    }
    eprintln!(
        "perf::storage_write_scaling commits={COMMITS} hunks={} total_ms={}",
        COMMITS * HUNKS_PER_COMMIT,
        total.elapsed().as_millis()
    );
}
