//! Reranked search latency while the engine indexes, against an idle engine.
//! Real models on CPU. A search starts every `PACE`, so two builds of the
//! engine do the same work and their indexing times can be compared too.
//!
//! ```sh
//! cargo test -p ohara-perf-tests --release -- --ignored search_during_indexing --nocapture
//! ```

use anyhow::{ensure, Result};
use ohara_core::query::PatternQuery;
use ohara_embed::{EmbedProvider, LazyFastEmbedProvider, LazyFastEmbedReranker};
use ohara_engine::RetrievalEngine;
use ohara_perf_tests::workspace_root;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const QUERIES: [&str; 4] = [
    "retry with exponential backoff",
    "add timeout to http client",
    "cache invalidation after a write",
    "parse config file from environment",
];
const PACE: Duration = Duration::from_secs(5);

fn run(command: &mut Command) -> Result<()> {
    let out = command.output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{command:?}: {stderr}");
    Ok(())
}

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    run(Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=bench", "-c", "user.email=bench@ohara.test"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args))
}

/// Add `commits` commits that each create `files` ten-line files.
fn add_commits(repo: &Path, label: &str, commits: usize, files: usize) -> Result<()> {
    for commit in 0..commits {
        for file in 0..files {
            let body: String = (0..10)
                .map(|line| {
                    format!("pub fn {label}_{commit}_{file}_{line}(value: u64) -> u64 {{ value * {line} }}\n")
                })
                .collect();
            std::fs::write(repo.join(format!("{label}_{commit}_{file}.rs")), body)?;
        }
        git(repo, &["add", "-A"])?;
        git(repo, &["commit", "-q", "-m", &format!("{label} {commit}")])?;
    }
    Ok(())
}

fn index_args(path: PathBuf) -> ohara_cli::commands::index::Args {
    ohara_cli::commands::index::Args {
        path,
        interactive: false,
        incremental: false,
        force: false,
        rebuild: false,
        yes: false,
        commit_batch: Some(64),
        threads: Some(0),
        no_progress: true,
        profile: false,
        embed_provider: Some(ohara_cli::commands::provider::ProviderArg::Cpu),
        resources: ohara_cli::resources::ResourcesArg::Auto,
        embed_batch: None,
        embed_cache: ohara_cli::commands::index::EmbedCacheArg::Off,
        workers: None,
    }
}

async fn search(engine: &RetrievalEngine, repo: &Path, text: &str) -> Result<u128> {
    let query = PatternQuery {
        query: text.into(),
        k: 5,
        language: None,
        since_unix: None,
        no_rerank: false,
    };
    let start = Instant::now();
    engine.find_pattern(repo, query).await?;
    Ok(start.elapsed().as_millis())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "perf; downloads embedder + reranker on first run"]
async fn search_during_indexing() -> Result<()> {
    let home = tempfile::tempdir()?;
    std::env::set_var("OHARA_HOME", home.path());
    let scratch = tempfile::tempdir()?;
    let repo = scratch.path().join("repo");
    let root = workspace_root();
    run(Command::new("bash").arg(root.join("tests/perf/build_context_eval_fixture.sh")))?;
    run(Command::new("git")
        .args(["clone", "-q"])
        .arg(root.join("target/perf-fixtures/context-engine-eval"))
        .arg(&repo))?;
    ohara_cli::commands::index::run(index_args(repo.clone()), true).await?;
    let engine = Arc::new(RetrievalEngine::new(
        Arc::new(LazyFastEmbedProvider::with_provider(EmbedProvider::Cpu)),
        Arc::new(LazyFastEmbedReranker::with_provider(EmbedProvider::Cpu)),
    ));
    search(&engine, &repo, "load both models").await?;

    for (label, commits, files) in [("small", 60, 1), ("large", 8, 32)] {
        add_commits(&repo, label, commits, files)?;
        let started = Instant::now();
        let job = {
            let (engine, repo) = (engine.clone(), repo.clone());
            tokio::spawn(async move {
                let outcome = engine.index_worktree(&repo).await;
                (outcome, Instant::now())
            })
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut during = vec![];
        for text in QUERIES.iter().cycle() {
            let next = Instant::now() + PACE;
            let ms = search(&engine, &repo, text).await?;
            if job.is_finished() {
                break;
            }
            during.push(ms);
            tokio::time::sleep_until(next.into()).await;
        }
        let (outcome, ended) = job.await?;
        outcome?;
        let mut idle = vec![];
        for text in QUERIES {
            idle.push(search(&engine, &repo, text).await?);
        }
        println!(
            "perf::search_during_indexing {label} commits: during={during:?} ms, idle after={idle:?} ms, indexing={:.1}s",
            (ended - started).as_secs_f64()
        );
    }
    Ok(())
}
