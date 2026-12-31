//! Search latency for repeated and new queries, idle and while the daemon's
//! own indexing uses the same embedding model. Real models, CPU.
//!
//! cargo test -p ohara-perf-tests --release -- --ignored query_embedding_cache --nocapture

use anyhow::{ensure, Context, Result};
use ohara_core::query::PatternQuery;
use ohara_engine::RetrievalEngine;
use ohara_perf_tests::workspace_root;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

const QUERIES: [&str; 6] = [
    "retry with exponential backoff",
    "add timeout to http client",
    "how was login error handling added before",
    "cache invalidation after a write",
    "parse config file from environment",
    "sqlite migration for a new index",
];
const REPEATS: usize = 12;
const LOAD_COMMITS: usize = 60;

fn run(command: &mut Command) -> Result<()> {
    let out = command.output()?;
    ensure!(
        out.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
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

fn clone_fixture(main: &Path) -> Result<()> {
    let root = workspace_root();
    run(Command::new("bash").arg(root.join("tests/perf/build_context_eval_fixture.sh")))?;
    run(Command::new("git")
        .args(["clone", "-q"])
        .arg(root.join("target/perf-fixtures/context-engine-eval"))
        .arg(main))
}

fn add_load_commits(main: &Path) -> Result<()> {
    for commit in 0..LOAD_COMMITS {
        let body: String = (0..30)
            .map(|line| format!("pub fn step_{commit}_{line}(value: u64) -> u64 {{ value.wrapping_mul({line}) + {commit} }}\n"))
            .collect();
        std::fs::write(main.join(format!("load_{commit}.rs")), body)?;
        git(main, &["add", "-A"])?;
        git(
            main,
            &["commit", "-q", "-m", &format!("load: step table {commit}")],
        )?;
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

async fn search(engine: &RetrievalEngine, repo: &Path, text: &str, no_rerank: bool) -> Result<f64> {
    let query = PatternQuery {
        query: text.into(),
        k: 5,
        language: None,
        since_unix: None,
        no_rerank,
    };
    let start = Instant::now();
    engine.find_pattern(repo, query).await?;
    Ok(start.elapsed().as_secs_f64() * 1000.0)
}

fn report(label: &str, mut ms: Vec<f64>) {
    ms.sort_by(f64::total_cmp);
    let at = |pct: usize| ms[(ms.len() * pct / 100).min(ms.len() - 1)];
    println!(
        "bench {label}: n={} p50={:.1} p95={:.1} max={:.1}",
        ms.len(),
        at(50),
        at(95),
        ms[ms.len() - 1]
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "perf; downloads the embedder and reranker on first run"]
async fn query_embedding_cache() -> Result<()> {
    let home = tempfile::tempdir()?;
    std::env::set_var("OHARA_HOME", home.path());
    let scratch = tempfile::tempdir()?;
    let main = scratch.path().join("main");
    clone_fixture(&main)?;
    ohara_cli::commands::index::run(index_args(main.clone()), true).await?;

    let embedder = Arc::new(
        tokio::task::spawn_blocking(|| {
            ohara_embed::FastEmbedProvider::with_provider(ohara_embed::EmbedProvider::Cpu)
        })
        .await??,
    );
    let reranker = Arc::new(
        tokio::task::spawn_blocking(|| {
            ohara_embed::FastEmbedReranker::with_provider(ohara_embed::EmbedProvider::Cpu)
        })
        .await??,
    );
    let engine = Arc::new(RetrievalEngine::new(embedder, reranker));
    // Open the repo and warm both sessions with an unrelated query.
    search(&engine, &main, "warm up the sessions", false).await?;

    let mut first = vec![];
    for text in QUERIES {
        first.push(search(&engine, &main, text, true).await?);
    }
    report("idle, first time, no rerank", first);
    for (label, no_rerank, repeats) in [
        ("idle, repeated, no rerank", true, REPEATS),
        ("idle, repeated, reranked", false, 3),
    ] {
        let mut ms = vec![];
        for _ in 0..repeats {
            for text in QUERIES {
                ms.push(search(&engine, &main, text, no_rerank).await?);
            }
        }
        report(label, ms);
    }

    add_load_commits(&main)?;
    let started = Instant::now();
    let job = {
        let (engine, main) = (engine.clone(), main.clone());
        tokio::spawn(async move { engine.index_worktree(&main).await })
    };
    let (mut plain, mut reranked) = (vec![], vec![]);
    let mut turn = 0;
    // One search every 1.5 s and no reranking, so both builds do equal work.
    let fixed_pace = std::env::var_os("BENCH_FIXED_PACE").is_some();
    while !job.is_finished() {
        let no_rerank = fixed_pace || turn % 8 != 7;
        let began = Instant::now();
        let ms = search(&engine, &main, QUERIES[turn % QUERIES.len()], no_rerank).await?;
        if job.is_finished() {
            break;
        }
        match no_rerank {
            true => plain.push(ms),
            false => reranked.push(ms),
        }
        turn += 1;
        let pause = match fixed_pace {
            true => std::time::Duration::from_millis(1500).saturating_sub(began.elapsed()),
            false => std::time::Duration::from_millis(100),
        };
        tokio::time::sleep(pause).await;
    }
    let outcome = job.await?.context("index job")?;
    println!(
        "bench indexing: {} commits in {:.1}s",
        outcome.new_commits,
        started.elapsed().as_secs_f64()
    );
    report("indexing, repeated, no rerank", plain);
    if !reranked.is_empty() {
        report("indexing, repeated, reranked", reranked);
    }
    Ok(())
}
