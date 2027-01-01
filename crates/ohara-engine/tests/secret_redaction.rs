//! Regression tests: secrets committed to history must not leave ohara.

use ohara_core::explain::ExplainQuery;
use ohara_core::query::PatternQuery;
use ohara_core::storage::{CommitRecord, HunkRecord};
use ohara_core::types::{ChangeKind, CommitMeta, Hunk, RepoId};
use ohara_core::StorageWrite;
use ohara_engine::RetrievalEngine;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

struct ZeroEmbedder;

#[async_trait::async_trait]
impl ohara_core::EmbeddingProvider for ZeroEmbedder {
    fn dimension(&self) -> usize {
        384
    }
    fn model_id(&self) -> &str {
        "dummy"
    }
    async fn embed_batch(&self, texts: &[String]) -> ohara_core::Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|_| vec![0.0; 384]).collect())
    }
}

struct ZeroReranker;

#[async_trait::async_trait]
impl ohara_core::embed::RerankProvider for ZeroReranker {
    async fn rerank(&self, _: &str, candidates: &[&str]) -> ohara_core::Result<Vec<f32>> {
        Ok(vec![0.0; candidates.len()])
    }
}

/// Holds `OHARA_HOME` stable for one test.
fn isolated_home() -> (MutexGuard<'static, ()>, tempfile::TempDir) {
    static LOCK: Mutex<()> = Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("OHARA_HOME", home.path());
    (guard, home)
}

/// Assembled at run time so no scanner mistakes it for a real secret.
fn fake_secret() -> String {
    ["zqLm4", "9fK2", "xT7vQ"].concat()
}

fn commit_all(repo: &git2::Repository, message: &str) -> String {
    let mut index = repo.index().unwrap();
    index
        .add_all(["*"], git2::IndexAddOption::FORCE, None)
        .unwrap();
    index.update_all(["*"], None).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("a", "a@a").unwrap();
    let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        message,
        &tree,
        &parents,
    )
    .unwrap()
    .to_string()
}

fn repo_id(root: &Path) -> RepoId {
    let first = ohara_git::GitWalker::open(root)
        .unwrap()
        .first_commit_sha()
        .unwrap();
    RepoId::from_parts(&first, &root.to_string_lossy())
}

async fn open_storage(root: &Path) -> Arc<ohara_storage::SqliteStorage> {
    let path = ohara_core::paths::index_db_path(&repo_id(root)).unwrap();
    Arc::new(ohara_storage::SqliteStorage::open(&path).await.unwrap())
}

fn engine() -> RetrievalEngine {
    RetrievalEngine::new(Arc::new(ZeroEmbedder), Arc::new(ZeroReranker))
}

fn pattern(query: &str, k: u8) -> PatternQuery {
    PatternQuery {
        query: query.into(),
        k,
        language: None,
        since_unix: None,
        no_rerank: true,
    }
}

fn explain(file: &str) -> ExplainQuery {
    ExplainQuery {
        file: file.into(),
        line_start: 1,
        line_end: 10,
        k: 10,
        include_diff: true,
        include_related: true,
    }
}

fn database_bytes(dir: &Path, out: &mut Vec<u8>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => database_bytes(&path, out),
            false => out.extend(std::fs::read(&path).unwrap()),
        }
    }
}

/// `.env` added then deleted, a secret in ordinary code and in a commit
/// message, and a key file that stays at HEAD.
fn repo_with_secrets() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let repo = git2::Repository::init(&root).unwrap();
    let secret = fake_secret();
    std::fs::write(root.join(".env"), format!("PAYMENTS_API_KEY={secret}\n")).unwrap();
    std::fs::write(
        root.join("config.rs"),
        format!("const PAYMENTS_API_KEY: &str = \"{secret}\";\n"),
    )
    .unwrap();
    std::fs::write(root.join("deploy.pem"), "payments deploy material\n").unwrap();
    commit_all(&repo, &format!("add payments config, token=\"{secret}\""));
    std::fs::remove_file(root.join(".env")).unwrap();
    commit_all(&repo, "drop payments env file");
    (dir, root)
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn freshly_indexed_secrets_are_neither_stored_nor_returned() {
    let (_guard, home) = isolated_home();
    let (_dir, root) = repo_with_secrets();
    std::fs::write(root.join("private.rs"), "fn zebra_only_symbol() {}\n").unwrap();
    std::fs::write(
        root.join("connect.rs"),
        format!(
            "fn stored_symbol() {{\n    let password = \"{}\";\n}}\n",
            fake_secret()
        ),
    )
    .unwrap();
    commit_all(&git2::Repository::open(&root).unwrap(), "add helper");
    std::fs::write(root.join(".oharaignore"), "private.rs\n").unwrap();
    let storage = open_storage(&root).await;
    ohara_core::Indexer::new(storage, Arc::new(ZeroEmbedder))
        .with_repo_root(root.clone())
        .run(
            &repo_id(&root),
            Arc::new(ohara_git::GitCommitSource::open(&root).unwrap()),
            Arc::new(ohara_parse::GitSymbolSource::open(&root).unwrap()),
        )
        .await
        .unwrap();

    let engine = engine();
    let found = engine
        .find_pattern(&root, pattern("payments api key config", 10))
        .await
        .unwrap();
    assert!(!found.hits.is_empty());
    let mut output = serde_json::to_string(&found).unwrap();
    for file in ["config.rs", "deploy.pem"] {
        let explained = engine.explain_change(&root, explain(file)).await.unwrap();
        output.push_str(&serde_json::to_string(&explained).unwrap());
    }
    assert!(!output.contains(&fake_secret()), "{output}");
    assert!(output.contains("[REDACTED]"), "{output}");
    assert!(
        found
            .hits
            .iter()
            .all(|h| h.file_path != ".env" && h.file_path != "deploy.pem"),
        "{output}"
    );

    let mut stored = Vec::new();
    database_bytes(home.path(), &mut stored);
    let stored = String::from_utf8_lossy(&stored);
    assert!(stored.contains("stored_symbol"), "HEAD symbols are stored");
    assert!(!stored.contains(&fake_secret()), "secret stored on disk");
    assert!(
        !stored.contains("zebra_only_symbol"),
        "HEAD symbols of an ignored file were stored"
    );
}

/// A commit row and hunks exactly as an older ohara stored them.
async fn store_unredacted(
    storage: &ohara_storage::SqliteStorage,
    id: &RepoId,
    sha: &str,
    hunks: &[(String, String)],
) {
    let meta = CommitMeta {
        commit_sha: sha.into(),
        parent_sha: None,
        is_merge: false,
        author: None,
        ts: 1_700_000_000,
        message: format!("payments config, token=\"{}\"", fake_secret()),
    };
    let record = CommitRecord {
        ulid: ohara_core::ulid_for_commit(meta.ts, sha).to_string(),
        meta,
        message_emb: vec![0.0; 384],
    };
    let rows: Vec<HunkRecord> = hunks
        .iter()
        .map(|(path, diff)| HunkRecord {
            hunk: Hunk {
                commit_sha: sha.into(),
                file_path: path.clone(),
                language: None,
                change_kind: ChangeKind::Added,
                diff_text: diff.clone(),
            },
            diff_emb: vec![0.0; 384],
            semantic_text: diff.clone(),
            symbols: Vec::new(),
        })
        .collect();
    storage
        .put_commit_with_hunks(id, &record, &rows)
        .await
        .unwrap();
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn old_index_is_redacted_and_filtered_at_query_time() {
    let (_guard, _home) = isolated_home();
    let (_dir, root) = repo_with_secrets();
    let first = ohara_git::GitWalker::open(&root)
        .unwrap()
        .first_commit_sha()
        .unwrap();
    let secret = fake_secret();

    // Far more ignored hunks than one retrieval lane holds, all of which
    // outrank the two that may be returned.
    let mut hunks: Vec<(String, String)> = (0..150)
        .map(|i| {
            (
                format!("env{i}/.env"),
                format!("+payments api key PAYMENTS_API_KEY={secret}\n"),
            )
        })
        .collect();
    hunks.push((
        "settings.txt".into(),
        "rename from .env\nrename to settings.txt\n payments api key\n".into(),
    ));
    let filler = "unrelated words ".repeat(40);
    hunks.push((
        "config.rs".into(),
        format!("+const PAYMENTS_API_KEY: &str = \"{secret}\"; // {filler}\n"),
    ));
    hunks.push(("notes.md".into(), format!("+payments {filler}\n")));
    hunks.push(("deploy.pem".into(), "+payments deploy material\n".into()));
    let storage = open_storage(&root).await;
    store_unredacted(&storage, &repo_id(&root), &first, &hunks).await;

    let engine = engine();
    let query = || pattern("payments api key", 2);
    let found = engine.find_pattern(&root, query()).await.unwrap();
    let mut paths: Vec<&str> = found.hits.iter().map(|h| h.file_path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(paths, ["config.rs", "notes.md"]);
    let mut output = serde_json::to_string(&found).unwrap();
    for file in ["config.rs", "deploy.pem"] {
        let explained = engine.explain_change(&root, explain(file)).await.unwrap();
        if file == "deploy.pem" {
            assert!(explained.hits.iter().all(|h| h.diff_excerpt.is_empty()));
            let note = explained.meta.limitation.clone().unwrap_or_default();
            assert!(note.contains("withheld"), "{note}");
        }
        output.push_str(&serde_json::to_string(&explained).unwrap());
    }
    assert!(!output.contains(&secret), "{output}");

    // The same engine sees a new `.oharaignore` rule on the next query.
    std::fs::write(root.join(".oharaignore"), "notes.md\n").unwrap();
    let found = engine.find_pattern(&root, query()).await.unwrap();
    assert!(found.hits.iter().all(|h| h.file_path != "notes.md"));
}
