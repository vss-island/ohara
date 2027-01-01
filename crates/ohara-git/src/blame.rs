//! `git2::blame_file` wrapper: maps a contiguous, 1-based, inclusive
//! range of working-tree lines to one entry per distinct commit-of-origin.
//!
//! Plan 5 / Track A. Mirrors the `Repository: !Sync` pattern from
//! `GitWalker` / `GitCommitSource` — all blame work runs inside
//! `tokio::task::spawn_blocking` so the tool stays usable from async
//! callers.
//!
//! Every call opens the repository afresh: a long-lived handle keeps parsed
//! commits, whose parents change when a shallow clone is deepened.

use crate::worktree::{head_lines, history_repository};
use anyhow::{bail, Context, Result};
use git2::{BlameOptions, Oid, Repository};
use lru::LruCache;
use ohara_core::explain::{Blame, BlameRange, BlameSource, CommitLookup};
use ohara_core::types::CommitMeta;
use std::collections::{BTreeMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

/// LRU capacity of [`HistoryCache`], in files.
const CACHED_FILES: usize = 64;

/// What a HEAD blame depends on. It is immutable for a given key, so nothing
/// ever needs invalidating; working-tree edits are applied after the lookup.
#[derive(PartialEq, Eq, Hash)]
struct HistoryKey {
    head: Oid,
    file: String,
    /// Content of `$GIT_COMMON_DIR/shallow`.
    shallow: String,
}

/// The commit of origin of each line of a file at HEAD.
struct History {
    lines: Vec<Oid>,
    /// Commits in `lines` whose parents a shallow clone left out.
    boundaries: HashSet<Oid>,
}

type HistoryCache = Mutex<LruCache<HistoryKey, Arc<History>>>;

pub struct Blamer {
    repo_path: PathBuf,
    cache: Arc<HistoryCache>,
}

impl Blamer {
    /// Open the repo at `path` (or any ancestor — uses
    /// `Repository::discover`). Failure to open is bubbled as an
    /// `anyhow::Error` so the CLI / MCP callers get a useful message.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let canonical = path.as_ref().to_path_buf();
        Repository::discover(&canonical).context("discover git repo")?;
        let capacity = NonZeroUsize::new(CACHED_FILES).unwrap_or(NonZeroUsize::MIN);
        Ok(Self {
            repo_path: canonical,
            cache: Arc::new(Mutex::new(LruCache::new(capacity))),
        })
    }

    /// Visible to internal callers (the MCP server constructs one
    /// `Blamer` per session and reuses it).
    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }
}

#[async_trait::async_trait]
impl BlameSource for Blamer {
    #[tracing::instrument(skip(self), fields(repo = %self.repo_path.display()))]
    async fn blame_range(
        &self,
        file: &str,
        line_start: u32,
        line_end: u32,
    ) -> ohara_core::Result<Blame> {
        // libgit2 is synchronous and blame is potentially expensive on long
        // histories, so don't block the async runtime.
        let path = self.repo_path.clone();
        let cache = self.cache.clone();
        let file = file.to_string();
        tokio::task::spawn_blocking(move || {
            blame_range_sync(&path, &cache, &file, line_start, line_end)
                .map_err(|e| ohara_core::OhraError::Git(format!("{e:#}")))
        })
        .await
        .map_err(|e| ohara_core::OhraError::Git(e.to_string()))?
    }
}

#[async_trait::async_trait]
impl CommitLookup for Blamer {
    async fn commit_meta(&self, sha: &str) -> ohara_core::Result<Option<CommitMeta>> {
        let path = self.repo_path.clone();
        let sha = sha.to_string();
        tokio::task::spawn_blocking(move || -> ohara_core::Result<Option<CommitMeta>> {
            let history = Repository::discover(&path)
                .context("discover git repo")
                .and_then(|checkout| history_repository(&checkout))
                .map_err(|e| ohara_core::OhraError::Git(format!("{e:#}")))?;
            let Ok(oid) = Oid::from_str(&sha) else {
                return Ok(None);
            };
            let Ok(commit) = history.find_commit(oid) else {
                return Ok(None);
            };
            Ok(Some(crate::walker::commit_meta(&commit)))
        })
        .await
        .map_err(|e| ohara_core::OhraError::Git(e.to_string()))?
    }
}

/// `file` without `.` components, as git trees spell it.
fn repo_relative(file: &str) -> Result<String> {
    let mut parts = Vec::new();
    for component in Path::new(file).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part.to_string_lossy()),
            _ => bail!("file must be a path relative to the repository root: {file}"),
        }
    }
    Ok(parts.join("/"))
}

fn blame_range_sync(
    path: &Path,
    cache: &HistoryCache,
    file: &str,
    line_start: u32,
    line_end: u32,
) -> Result<Blame> {
    if line_start == 0 || line_end < line_start {
        return Ok(Blame::default());
    }
    let file = repo_relative(file)?;
    let checkout = Repository::discover(path).context("discover git repo")?;
    let history = history_repository(&checkout)?;
    // An unborn HEAD has committed nothing.
    let head = checkout.head().ok().and_then(|h| h.peel_to_commit().ok());
    let tree = head
        .as_ref()
        .map(|c| c.tree())
        .transpose()
        .context("HEAD tree")?;
    let map = head_lines(&checkout, tree.as_ref(), &file)?;

    let first = line_start as usize - 1;
    let end = map.len().min(line_end as usize);
    let Some(queried) = map.get(first..end) else {
        return Ok(Blame::default());
    };
    let origins = match head {
        Some(head) if queried.iter().any(Option::is_some) => {
            Some(head_history(&history, cache, head.id(), &file)?)
        }
        _ => None,
    };

    // BTreeMap so the per-commit lines come out sorted, and final
    // iteration order is deterministic across runs (alphabetical by
    // SHA — recency ordering is the orchestrator's job, not blame's).
    let mut by_commit: BTreeMap<Oid, Vec<u32>> = BTreeMap::new();
    let mut uncommitted_lines = Vec::new();
    for (line, head_line) in (line_start..).zip(queried) {
        let origin = head_line.and_then(|n| origins.as_ref()?.lines.get(n as usize - 1));
        match origin {
            Some(&oid) => by_commit.entry(oid).or_default().push(line),
            None => uncommitted_lines.push(line),
        }
    }
    let ranges = by_commit
        .into_iter()
        .map(|(oid, lines)| BlameRange {
            commit_sha: oid.to_string(),
            lines,
            shallow_boundary: origins
                .as_ref()
                .is_some_and(|h| h.boundaries.contains(&oid)),
        })
        .collect();
    Ok(Blame {
        ranges,
        uncommitted_lines,
    })
}

/// Blame of the whole of `file` at `head`, cached.
fn head_history(
    repo: &Repository,
    cache: &HistoryCache,
    head: Oid,
    file: &str,
) -> Result<Arc<History>> {
    let shallow = std::fs::read_to_string(repo.path().join("shallow")).unwrap_or_default();
    let key = HistoryKey {
        head,
        file: file.to_string(),
        shallow,
    };
    // A poisoned lock only costs the caching.
    if let Some(hit) = cache.lock().ok().and_then(|mut c| c.get(&key).cloned()) {
        return Ok(hit);
    }

    let mut options = BlameOptions::new();
    options.newest_commit(head);
    let blame = repo
        .blame_file(Path::new(file), Some(&mut options))
        .context("blame_file")?;
    let mut lines = Vec::new();
    for hunk in blame.iter() {
        lines.resize(lines.len() + hunk.lines_in_hunk(), hunk.final_commit_id());
    }

    // `shallow` also lists real root commits when the clone depth reaches
    // them; only a commit that records a parent was cut off.
    let mut boundaries = HashSet::new();
    for oid in key.shallow.lines().filter_map(|l| Oid::from_str(l).ok()) {
        if !lines.contains(&oid) {
            continue;
        }
        let commit = repo.find_commit(oid).context("shallow commit")?;
        let header = commit.raw_header_bytes();
        if header
            .split(|&b| b == b'\n')
            .any(|l| l.starts_with(b"parent "))
        {
            boundaries.insert(oid);
        }
    }

    let history = Arc::new(History { lines, boundaries });
    if let Ok(mut cache) = cache.lock() {
        cache.put(key, history.clone());
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;
    use git2::{Repository, Signature};
    use std::fs;

    fn init_with_one_file(dir: &Path, lines: &[&str], commit_msg: &str) -> Repository {
        let repo = Repository::init(dir).unwrap();
        let sig = Signature::now("a", "a@a").unwrap();
        let body = lines.join("\n") + "\n";
        fs::write(dir.join("src.rs"), body).unwrap();
        let mut idx = repo.index().unwrap();
        idx.add_path(Path::new("src.rs")).unwrap();
        idx.write().unwrap();
        let tree_id = idx.write_tree().unwrap();
        {
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, commit_msg, &tree, &[])
                .unwrap();
        }
        repo
    }

    /// Append more lines to `src.rs` and produce a second commit whose
    /// parent is the current HEAD. Returns the new HEAD commit's SHA.
    fn append_commit(dir: &Path, repo: &Repository, additional: &[&str], msg: &str) -> String {
        let sig = Signature::now("b", "b@b").unwrap();
        let existing = fs::read_to_string(dir.join("src.rs")).unwrap();
        let body = existing + &(additional.join("\n") + "\n");
        fs::write(dir.join("src.rs"), body).unwrap();
        let mut idx = repo.index().unwrap();
        idx.add_path(Path::new("src.rs")).unwrap();
        idx.write().unwrap();
        let tree_id = idx.write_tree().unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        let oid = {
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &[&head])
                .unwrap()
        };
        oid.to_string()
    }

    #[tokio::test]
    async fn blame_range_returns_one_commit_for_single_author_lines() {
        // Plan 5 / Task 5.r: a single-commit repo means every blamed line
        // resolves to the same SHA. Blamer::blame_range must collapse
        // that into exactly one BlameRange entry whose `lines` covers
        // the queried range.
        let dir = tempfile::tempdir().unwrap();
        init_with_one_file(
            dir.path(),
            &["fn one() {}", "fn two() {}", "fn three() {}"],
            "initial",
        );
        let blamer = Blamer::open(dir.path()).unwrap();
        let out = blamer.blame_range("src.rs", 1, 3).await.unwrap().ranges;
        assert_eq!(out.len(), 1, "single-author range collapses to one entry");
        assert_eq!(out[0].lines, vec![1, 2, 3]);
        assert!(!out[0].commit_sha.is_empty());
    }

    #[tokio::test]
    async fn blame_range_returns_distinct_commits_for_multi_author_range() {
        // Plan 5 / Task 6.r: lines 1-3 come from commit A, lines 4-6 from
        // commit B. blame_range must return two BlameRange entries with
        // disjoint `lines` Vecs.
        let dir = tempfile::tempdir().unwrap();
        let repo = init_with_one_file(
            dir.path(),
            &["fn one() {}", "fn two() {}", "fn three() {}"],
            "initial",
        );
        let head_after_first = repo.head().unwrap().target().unwrap().to_string();
        let head_after_second = append_commit(
            dir.path(),
            &repo,
            &["fn four() {}", "fn five() {}", "fn six() {}"],
            "add more",
        );
        assert_ne!(head_after_first, head_after_second);

        let blamer = Blamer::open(dir.path()).unwrap();
        let out = blamer.blame_range("src.rs", 1, 6).await.unwrap().ranges;
        assert_eq!(out.len(), 2, "two distinct origin commits");
        // The BTreeMap ordering is alphabetical-by-sha; assert against the
        // membership rather than order so the test isn't flaky.
        let mut seen: std::collections::HashMap<String, Vec<u32>> =
            std::collections::HashMap::new();
        for r in &out {
            seen.insert(r.commit_sha.clone(), r.lines.clone());
        }
        assert_eq!(seen.get(&head_after_first), Some(&vec![1, 2, 3]));
        assert_eq!(seen.get(&head_after_second), Some(&vec![4, 5, 6]));
    }

    #[tokio::test]
    async fn blame_range_clamps_to_file_length() {
        // Plan 5 / Task 6.r: a caller asking for lines 1..=999 against a
        // 3-line file should still get the 3 attributed lines (not an
        // error, not a panic). The orchestrator relies on this clamp to
        // implement the `lines_queried` _meta field.
        let dir = tempfile::tempdir().unwrap();
        init_with_one_file(dir.path(), &["a", "b", "c"], "initial");
        let blamer = Blamer::open(dir.path()).unwrap();
        let out = blamer.blame_range("src.rs", 1, 999).await.unwrap().ranges;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].lines, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn blamer_commit_meta_reads_git_and_returns_none_for_unknown_sha() {
        use ohara_core::explain::CommitLookup;
        let dir = tempfile::tempdir().unwrap();
        let repo = init_with_one_file(dir.path(), &["a", "b"], "initial msg");
        let head = repo.head().unwrap().target().unwrap().to_string();
        let blamer = Blamer::open(dir.path()).unwrap();
        let meta = blamer.commit_meta(&head).await.unwrap().unwrap();
        assert_eq!(meta.commit_sha, head);
        assert_eq!(meta.author.as_deref(), Some("a"));
        assert_eq!(meta.message, "initial msg");
        let missing = "1".repeat(40);
        assert!(blamer.commit_meta(&missing).await.unwrap().is_none());
        assert!(blamer.commit_meta("not-a-sha").await.unwrap().is_none());
    }

    // The daemon keeps one `Blamer` for as long as it runs.
    #[tokio::test]
    async fn one_blamer_sees_an_unshallow() {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin");
        let repo = init_with_one_file(
            &{
                fs::create_dir(&origin).unwrap();
                origin.clone()
            },
            &["a"],
            "first",
        );
        append_commit(&origin, &repo, &["b"], "second");
        let git = |at: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(at)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        let url = format!("file://{}", origin.display());
        git(dir.path(), &["clone", "-q", "--depth", "1", &url, "clone"]);
        let clone = dir.path().join("clone");

        let blamer = Blamer::open(&clone).unwrap();
        let shallow = blamer.blame_range("src.rs", 1, 2).await.unwrap().ranges;
        assert_eq!(shallow.len(), 1);
        assert!(shallow[0].shallow_boundary);

        git(&clone, &["fetch", "-q", "--unshallow"]);
        let full = blamer.blame_range("src.rs", 1, 2).await.unwrap().ranges;
        assert_eq!(full.len(), 2);
        assert!(full.iter().all(|r| !r.shallow_boundary));
    }
}
