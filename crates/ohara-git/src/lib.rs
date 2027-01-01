//! libgit2 wrapper: walk commits, diff, blame.
//!
//! Three public entry points:
//! - [`GitWalker`]: revwalk + per-commit metadata, used by the indexer
//!   to enumerate work.
//! - [`Blamer`]: range-blame for `explain_change` — maps
//!   `(file, start, end)` to the commits that last touched those lines.
//! - [`GitCommitSource`]: the async [`ohara_core::indexer::CommitSource`]
//!   impl that the indexer drives; offloads libgit2 calls to
//!   `spawn_blocking` so revwalk doesn't stall the runtime.

pub mod blame;
pub mod diff;
pub mod head;
pub mod identity;
pub mod visibility;
pub mod walker;
mod worktree;

pub use blame::Blamer;
pub use head::read_head;
pub use identity::RepoIdentity;
pub use visibility::{
    any_unreachable, checkout_heads, merge_base, reachable_commit_shas, GitVisibility,
};
pub use walker::GitWalker;

use anyhow::Result;
use ohara_core::indexer::CommitSource;
use ohara_core::query::CommitsBehind;
use ohara_core::types::{CommitMeta, Hunk};
use std::sync::{Arc, Mutex};

/// Idle `git2::Repository` handles for one path.
///
/// A handle can serve one thread at a time, so index workers sharing a
/// single one would extract diffs strictly one after another. Each reader
/// takes a handle, or opens one when none is idle, and hands it back; the
/// pool therefore grows to the number of concurrent readers.
struct RepositoryPool {
    path: std::path::PathBuf,
    idle: Mutex<Vec<git2::Repository>>,
}

impl RepositoryPool {
    fn with<T>(
        &self,
        read: impl FnOnce(&git2::Repository) -> ohara_core::Result<T>,
    ) -> ohara_core::Result<T> {
        let pooled = self.idle().pop();
        let repo = match pooled {
            Some(repo) => repo,
            None => git2::Repository::discover(&self.path)
                .map_err(|e| ohara_core::OhraError::Git(format!("open repo: {e}")))?,
        };
        let out = read(&repo);
        self.idle().push(repo);
        out
    }

    /// The list is only ever pushed to and popped from, so it is intact
    /// even if a thread panicked while holding the lock.
    fn idle(&self) -> std::sync::MutexGuard<'_, Vec<git2::Repository>> {
        self.idle.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Async [`CommitSource`] backed by a pool of `git2::Repository` handles.
///
/// libgit2 is fundamentally synchronous, so every method offloads its
/// repo work to `tokio::task::spawn_blocking`. Per-commit reads take a
/// handle from the pool so parallel index workers do not wait for each
/// other; history walks open a new [`GitWalker`].
pub struct GitCommitSource {
    repo_path: std::path::PathBuf,
    repos: Arc<RepositoryPool>,
}

impl GitCommitSource {
    /// Discover the repo containing `path` and validate that a
    /// [`GitWalker`] can also open it. Returns an error if `path` is
    /// not inside a git working tree, or if libgit2 can't read its
    /// `.git/`.
    pub fn open<P: AsRef<std::path::Path>>(path: P) -> Result<Self> {
        let canonical = path.as_ref().to_path_buf();
        let repo = git2::Repository::discover(&canonical)
            .map_err(|e| anyhow::anyhow!("discover repo: {e}"))?;
        // Validate that walker can also open it (sanity check for a clean error path).
        let _ = GitWalker::open(&canonical)?;
        Ok(Self {
            repos: Arc::new(RepositoryPool {
                path: canonical.clone(),
                idle: Mutex::new(vec![repo]),
            }),
            repo_path: canonical,
        })
    }

    /// Path the repo was opened at — the `git discover`'d working-tree
    /// root, not the original `path` argument.
    pub fn repo_path(&self) -> &std::path::Path {
        &self.repo_path
    }

    /// Open a fresh `GitWalker` for synchronous use. A new walker is returned
    /// each call because `git2::Repository`'s revwalk borrows mutably and
    /// sharing it across the async boundary is awkward.
    pub fn walker(&self) -> Result<GitWalker> {
        GitWalker::open(&self.repo_path)
    }
}

#[async_trait::async_trait]
impl CommitSource for GitCommitSource {
    #[tracing::instrument(skip(self), fields(repo = %self.repo_path.display()))]
    async fn list_commits(&self, since: Option<&str>) -> ohara_core::Result<Vec<CommitMeta>> {
        let since = since.map(str::to_string);
        let path = self.repo_path.clone();
        tokio::task::spawn_blocking(move || -> ohara_core::Result<Vec<CommitMeta>> {
            // list_commits opens its own GitWalker because Repository's revwalk
            // borrows &self mutably; cleaner to construct a fresh walker per call
            // for now (open() cost is one-time on the GitWalker side).
            let w = GitWalker::open(&path)
                .map_err(|e| ohara_core::OhraError::Git(format!("list_commits: open: {e}")))?;
            w.list_commits(since.as_deref())
                .map_err(|e| ohara_core::OhraError::Git(format!("list_commits: {e}")))
        })
        .await
        .map_err(|e| ohara_core::OhraError::Git(format!("list_commits: join: {e}")))?
    }

    #[tracing::instrument(skip(self), fields(repo = %self.repo_path.display()))]
    async fn list_commits_hiding(&self, hide: &[String]) -> ohara_core::Result<Vec<CommitMeta>> {
        let hide = hide.to_vec();
        let path = self.repo_path.clone();
        tokio::task::spawn_blocking(move || -> ohara_core::Result<Vec<CommitMeta>> {
            let w = GitWalker::open(&path).map_err(|e| {
                ohara_core::OhraError::Git(format!("list_commits_hiding: open: {e}"))
            })?;
            let hide: Vec<&str> = hide.iter().map(String::as_str).collect();
            w.list_commits_hiding(&hide)
                .map_err(|e| ohara_core::OhraError::Git(format!("list_commits_hiding: {e}")))
        })
        .await
        .map_err(|e| ohara_core::OhraError::Git(format!("list_commits_hiding: join: {e}")))?
    }

    #[tracing::instrument(skip(self), fields(repo = %self.repo_path.display()))]
    async fn list_commits_from_hiding(
        &self,
        from: &str,
        hide: &[String],
    ) -> ohara_core::Result<Vec<CommitMeta>> {
        let from = from.to_string();
        let hide = hide.to_vec();
        let path = self.repo_path.clone();
        tokio::task::spawn_blocking(move || -> ohara_core::Result<Vec<CommitMeta>> {
            let w = GitWalker::open(&path).map_err(|e| {
                ohara_core::OhraError::Git(format!("list_commits_from_hiding: open: {e}"))
            })?;
            let hide: Vec<&str> = hide.iter().map(String::as_str).collect();
            w.list_commits_from_hiding(&from, &hide)
                .map_err(|e| ohara_core::OhraError::Git(format!("list_commits_from_hiding: {e}")))
        })
        .await
        .map_err(|e| ohara_core::OhraError::Git(format!("list_commits_from_hiding: join: {e}")))?
    }

    #[tracing::instrument(skip(self), fields(repo = %self.repo_path.display()))]
    async fn hunks_for_commit(&self, sha: &str) -> ohara_core::Result<Vec<Hunk>> {
        let sha = sha.to_string();
        let repos = self.repos.clone();
        tokio::task::spawn_blocking(move || {
            repos.with(|repo| {
                crate::diff::hunks_for_commit(repo, &sha)
                    .map_err(|e| ohara_core::OhraError::Git(format!("hunks_for_commit: {e}")))
            })
        })
        .await
        .map_err(|e| ohara_core::OhraError::Git(format!("hunks_for_commit: join: {e}")))?
    }

    /// Plan 11: read the post-image content of `path` at `sha`.
    /// Returns `Ok(None)` for files that don't exist at the commit
    /// (deleted, renamed-away) or whose content isn't valid UTF-8
    /// (binary blob — symbol attribution doesn't apply). Errors only
    /// on git lookup failures, not on missing-file or
    /// non-UTF-8 content.
    #[tracing::instrument(skip(self), fields(repo = %self.repo_path.display()))]
    async fn file_at_commit(&self, sha: &str, path: &str) -> ohara_core::Result<Option<String>> {
        let sha = sha.to_string();
        let path = path.to_string();
        let repos = self.repos.clone();
        tokio::task::spawn_blocking(move || repos.with(|repo| read_blob_text(repo, &sha, &path)))
            .await
            .map_err(|e| ohara_core::OhraError::Git(format!("file_at_commit: join: {e}")))?
    }
}

/// UTF-8 content of `path` at `sha`; see [`GitCommitSource`]'s
/// `file_at_commit` for when it is `None`.
fn read_blob_text(
    repo: &git2::Repository,
    sha: &str,
    path: &str,
) -> ohara_core::Result<Option<String>> {
    let oid = git2::Oid::from_str(sha)
        .map_err(|e| ohara_core::OhraError::Git(format!("parse oid {sha}: {e}")))?;
    let commit = repo
        .find_commit(oid)
        .map_err(|e| ohara_core::OhraError::Git(format!("find commit {sha}: {e}")))?;
    let tree = commit
        .tree()
        .map_err(|e| ohara_core::OhraError::Git(format!("tree for {sha}: {e}")))?;
    // get_path returns Err for missing entries — treat that as
    // "file not present at this commit" (Ok(None)) rather than
    // bubbling.
    let entry = match tree.get_path(std::path::Path::new(path)) {
        Ok(e) => e,
        Err(_) => return Ok(None),
    };
    // Gitlinks (submodule pointers) reference a commit oid that
    // lives in the submodule's repo, not ours. When the submodule
    // isn't initialized that oid won't be in the local odb and
    // to_object below would fail with Odb NotFound, aborting the
    // whole index pass. Symbol attribution doesn't apply to
    // submodule references anyway, so short-circuit to Ok(None).
    if entry.kind() == Some(git2::ObjectType::Commit) {
        return Ok(None);
    }
    let object = entry
        .to_object(repo)
        .map_err(|e| ohara_core::OhraError::Git(format!("entry to_object: {e}")))?;
    let blob = match object.into_blob() {
        Ok(b) => b,
        Err(_) => return Ok(None), // not a blob (symlink, etc.)
    };
    // Binary content -> None; symbol attribution is text-only.
    match std::str::from_utf8(blob.content()) {
        Ok(s) => Ok(Some(s.to_string())),
        Err(_) => Ok(None),
    }
}

/// Adapter implementing the git-free `CommitsBehind` trait from
/// `ohara-core`. Counts with [`GitWalker::count_commits_hiding`].
pub struct GitCommitsBehind {
    repo_path: std::path::PathBuf,
}

impl GitCommitsBehind {
    pub fn open<P: AsRef<std::path::Path>>(path: P) -> Result<Self> {
        let canonical = path.as_ref().to_path_buf();
        // Sanity check that we can open the repo.
        let _ = GitWalker::open(&canonical)?;
        Ok(Self {
            repo_path: canonical,
        })
    }
}

#[async_trait::async_trait]
impl CommitsBehind for GitCommitsBehind {
    async fn count_since(&self, since: Option<&str>) -> ohara_core::Result<u64> {
        let since = since.map(str::to_string);
        let path = self.repo_path.clone();
        tokio::task::spawn_blocking(move || -> ohara_core::Result<u64> {
            let w = GitWalker::open(&path)
                .map_err(|e| ohara_core::OhraError::Git(format!("count_since: open: {e}")))?;
            if let Some(s) = since.as_deref() {
                // As in `list_commits`, a malformed watermark is an error.
                git2::Oid::from_str(s)
                    .map_err(|e| ohara_core::OhraError::Git(format!("count_since: {e}")))?;
            }
            w.count_commits_hiding(since.as_deref().as_slice())
                .map_err(|e| ohara_core::OhraError::Git(format!("count_since: {e}")))
        })
        .await
        .map_err(|e| ohara_core::OhraError::Git(format!("count_since: join: {e}")))?
    }

    async fn count_hiding(&self, hide: &[String]) -> ohara_core::Result<u64> {
        let hide = hide.to_vec();
        let path = self.repo_path.clone();
        tokio::task::spawn_blocking(move || -> ohara_core::Result<u64> {
            let w = GitWalker::open(&path)
                .map_err(|e| ohara_core::OhraError::Git(format!("count_hiding: open: {e}")))?;
            let hide: Vec<&str> = hide.iter().map(String::as_str).collect();
            w.count_commits_hiding(&hide)
                .map_err(|e| ohara_core::OhraError::Git(format!("count_hiding: {e}")))
        })
        .await
        .map_err(|e| ohara_core::OhraError::Git(format!("count_hiding: join: {e}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use git2::{FileMode, Repository, Signature};
    use ohara_core::indexer::CommitSource;

    /// Build a single-commit repo whose tree contains exactly one
    /// entry: a gitlink (filemode 160000) pointing at a fabricated oid
    /// that does not exist in the local object database. Mirrors what
    /// `git submodule add` produces before `git submodule update --init`
    /// is run — the exact shape that triggered the questdb indexing
    /// failure. Returns the HEAD commit sha.
    fn init_repo_with_uninitialized_gitlink(dir: &std::path::Path) -> String {
        let repo = Repository::init(dir).unwrap();
        let sig = Signature::now("a", "a@a").unwrap();
        let mut tb = repo.treebuilder(None).unwrap();
        let fake_submodule_oid =
            git2::Oid::from_str("0123456789abcdef0123456789abcdef01234567").unwrap();
        tb.insert("subm", fake_submodule_oid, i32::from(FileMode::Commit))
            .unwrap();
        let tree_id = tb.write().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let oid = repo
            .commit(Some("HEAD"), &sig, &sig, "add submodule", &tree, &[])
            .unwrap();
        oid.to_string()
    }

    /// While one reader holds a handle another must still get in; with a
    /// single shared handle the inner read would deadlock.
    #[test]
    fn pool_serves_a_second_reader_while_the_first_is_reading() {
        let dir = tempfile::tempdir().unwrap();
        let sha = init_repo_with_uninitialized_gitlink(dir.path());
        let src = GitCommitSource::open(dir.path()).unwrap();
        let find = |repo: &Repository| Ok(repo.revparse_single(&sha).unwrap().id());
        let (outer, inner) = src
            .repos
            .with(|repo| Ok((find(repo)?, src.repos.with(find)?)))
            .unwrap();
        assert_eq!(outer, inner);
        assert_eq!(src.repos.idle().len(), 2, "both handles are kept for reuse");
        src.repos.with(find).unwrap();
        assert_eq!(src.repos.idle().len(), 2, "an idle handle is reused");
    }

    #[tokio::test]
    async fn commits_behind_counts_what_the_walk_lists() {
        let dir = tempfile::tempdir().unwrap();
        let sha = init_repo_with_uninitialized_gitlink(dir.path());
        let behind = GitCommitsBehind::open(dir.path()).unwrap();
        assert_eq!(behind.count_since(None).await.unwrap(), 1);
        assert_eq!(behind.count_since(Some(&sha)).await.unwrap(), 0);
        assert_eq!(behind.count_hiding(&[]).await.unwrap(), 1);
        assert_eq!(behind.count_hiding(&[sha]).await.unwrap(), 0);
        assert!(behind.count_since(Some("not-an-oid")).await.is_err());
    }

    /// Reproduces the questdb failure: indexing aborts with
    /// `entry to_object: object not found` when walking a commit that
    /// adds a submodule whose target commit isn't in the local odb.
    /// `file_at_commit` should treat gitlinks as not-applicable
    /// (`Ok(None)`) — symbol attribution doesn't apply to submodule
    /// references — instead of bubbling the lookup error and crashing
    /// the whole index pass.
    #[tokio::test]
    async fn file_at_commit_returns_none_for_uninitialized_gitlink() {
        let dir = tempfile::tempdir().unwrap();
        let sha = init_repo_with_uninitialized_gitlink(dir.path());
        let src = GitCommitSource::open(dir.path()).unwrap();
        let out = src.file_at_commit(&sha, "subm").await.unwrap();
        assert!(
            out.is_none(),
            "gitlink entry must produce Ok(None), got {out:?}"
        );
    }
}
