//! Query scaling bench: latency of each storage retrieval lane as the
//! index grows. Operator-run; not in CI. Needs no models.
//!
//! ```sh
//! cargo test -p ohara-perf-tests --release -- \
//!     --ignored storage_query_scaling --nocapture
//! ```
//!
//! `OHARA_PERF_HUNKS` overrides the final index size (default 60000).
//! Prints one `perf::storage_query_scaling` line per lane and size.

use ohara_core::storage::{CommitRecord, HunkRecord, StorageRead, StorageWrite};
use ohara_core::types::RepoId;
use ohara_core::types::{AttributionKind, ChangeKind, CommitMeta, Hunk, HunkSymbol, SymbolKind};
use ohara_storage::SqliteStorage;
use std::time::Instant;

const HUNKS_PER_COMMIT: usize = 5;
const DIFF_LINES: usize = 40;
const VOCABULARY: u64 = 20_000;
const LANE_K: u8 = 100;
const REPEATS: usize = 15;

/// Small deterministic generator, so runs are comparable.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Skewed towards small numbers, like word frequencies in code.
    fn word(&mut self) -> String {
        format!("w{}", (VOCABULARY as f64).powf(self.unit()) as u64)
    }
    fn embedding(&mut self) -> Vec<f32> {
        let v: Vec<f32> = (0..384).map(|_| (self.unit() - 0.5) as f32).collect();
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.into_iter().map(|x| x / norm).collect()
    }
}

fn sha(commit: usize) -> String {
    format!("{commit:040x}")
}

fn commit_record(rng: &mut Rng, commit: usize) -> CommitRecord {
    CommitRecord {
        meta: CommitMeta {
            commit_sha: sha(commit),
            parent_sha: None,
            is_merge: false,
            author: Some("perf".into()),
            ts: 1_700_000_000 + commit as i64,
            message: format!("change {} {}", rng.word(), rng.word()),
        },
        message_emb: rng.embedding(),
        ulid: String::new(),
    }
}

fn hunk_record(rng: &mut Rng, commit: usize, hunk: usize) -> HunkRecord {
    let diff_text: String = (0..DIFF_LINES)
        .map(|_| format!("+ let {} = {}({});\n", rng.word(), rng.word(), rng.word()))
        .collect();
    let mut record = HunkRecord::legacy(
        Hunk {
            commit_sha: sha(commit),
            file_path: format!("src/module_{}/file_{hunk}.rs", commit % 200),
            language: Some("rust".into()),
            change_kind: ChangeKind::Modified,
            diff_text,
        },
        rng.embedding(),
    );
    record.symbols = vec![HunkSymbol {
        kind: SymbolKind::Function,
        name: rng.word(),
        qualified_name: None,
        attribution: AttributionKind::ExactSpan,
    }];
    record
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "perf bench — opt in via --ignored storage_query_scaling --nocapture"]
async fn storage_query_scaling() {
    let target: usize = std::env::var("OHARA_PERF_HUNKS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60_000);
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(dir.path().join("perf.sqlite"))
        .await
        .expect("open SqliteStorage");
    let repo = RepoId::from_parts("perf", "/perf/repo");
    storage
        .open_repo(&repo, "/perf/repo", "perf")
        .await
        .expect("open_repo");

    let mut rng = Rng(7);
    let mut commit = 0usize;
    for size in [target / 4, target] {
        while commit * HUNKS_PER_COMMIT < size {
            let record = commit_record(&mut rng, commit);
            let hunks: Vec<HunkRecord> = (0..HUNKS_PER_COMMIT)
                .map(|hunk| hunk_record(&mut rng, commit, hunk))
                .collect();
            storage
                .put_commit_with_hunks(&repo, &record, &hunks)
                .await
                .expect("put_commit_with_hunks");
            commit += 1;
        }
        let query_embedding = rng.embedding();
        // w1..w20 appear in most hunks; w9000 in few.
        for (lane, text) in [
            ("knn", ""),
            ("bm25_text_common", "w1 w2"),
            ("bm25_text_rare", "w9000"),
            ("bm25_semantic_common", "w1 w2"),
            ("historical_symbol", "w12"),
        ] {
            let mut ms = Vec::with_capacity(REPEATS);
            let mut hits = 0usize;
            for _ in 0..REPEATS {
                let start = Instant::now();
                hits = match lane {
                    "knn" => {
                        storage
                            .knn_hunks(&repo, &query_embedding, LANE_K, None, None)
                            .await
                    }
                    "historical_symbol" => {
                        storage
                            .bm25_hunks_by_historical_symbol(&repo, text, LANE_K, None, None)
                            .await
                    }
                    "bm25_semantic_common" => {
                        storage
                            .bm25_hunks_by_semantic_text(&repo, text, LANE_K, None, None)
                            .await
                    }
                    _ => {
                        storage
                            .bm25_hunks_by_text(&repo, text, LANE_K, None, None)
                            .await
                    }
                }
                .expect("lane query")
                .len();
                ms.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            let first = ms[0];
            ms.sort_by(f64::total_cmp);
            eprintln!(
                "perf::storage_query_scaling hunks={size} lane={lane} first_ms={first:.1} p50_ms={:.1} hits={hits}",
                ms[REPEATS / 2]
            );
        }
    }
}
