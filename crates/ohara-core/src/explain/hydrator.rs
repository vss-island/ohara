//! Plan 21: hydration helpers extracted from `explain/mod.rs`.
//!
//! These were private free functions in the monolithic `explain.rs`.
//! Extracting them lets the hydrator be unit-tested with a `MockStorage`
//! without running a real `Blamer::blame_range`.

use crate::diff_text::{truncate_diff, DIFF_EXCERPT_MAX_LINES};
use crate::explain::{ExplainHit, RelatedCommit};
use crate::ignore::IgnoreFilter;
use crate::redact::{redact, redact_owned};
use crate::storage::StorageExplain;
use crate::types::{Provenance, RepoId};
use crate::Result;
use chrono::{DateTime, Utc};

/// Output of `hydrate_blame_results`. Mirrors the shape that
/// `explain_change` assembles from inline variables today; extracting
/// it into a named struct lets `explain/orchestrator.rs` compose the
/// final `(Vec<ExplainHit>, ExplainMeta)` without re-reading storage.
pub struct HydratedBlame {
    /// Enriched hits, ordered as they came from the blame ranges (sort
    /// to newest-first happens in the orchestrator after hydration so
    /// the orchestrator controls the `k` cap logic).
    pub hits: Vec<ExplainHit>,
    /// Fraction of queried lines that resolved to a commit.
    pub coverage: f32,
    /// Distinct commits blame found, resolvable or not.
    pub commits_total: usize,
    /// Uncommitted lines as inclusive ranges.
    pub uncommitted_lines: Vec<(u32, u32)>,
    /// Set when lines were missed or their origin is uncertain.
    pub limitation: Option<String>,
    /// Set when the related-commit enrichment was constrained.
    pub enrichment_limitation: Option<String>,
    /// Contextual neighbours from `collect_related_commits`. Empty when
    /// `query.include_related` is false.
    pub related_commits: Vec<RelatedCommit>,
    /// Clamped line range derived from the blame output.
    pub clamped_range: (u32, u32),
}

/// Inputs to [`hydrate_blame_results`], grouped so the two call sites
/// (the cache-miss orchestrator and the cache-hit engine path) can use
/// named fields rather than four positional arguments. Adding a new
/// input here only requires updating the call sites that need to set
/// it explicitly — the rest can leave the field at its default once
/// one is supplied.
pub struct HydrateInputs<'a> {
    pub storage: &'a dyn StorageExplain,
    pub blame: super::Blame,
    pub query: &'a super::ExplainQuery,
    pub repo_id: &'a RepoId,
    /// Resolves blame SHAs that storage does not hold. `None` keeps the
    /// skip-and-report behaviour for every unindexed SHA.
    pub git_fallback: Option<&'a dyn super::CommitLookup>,
    /// Diff excerpts of ignored files are withheld.
    pub ignore: &'a dyn IgnoreFilter,
}

/// Hydrate a pre-computed [`super::Blame`] into `HydratedBlame`.
///
/// Uses `Storage::get_commits_by_sha` (Task B.1) to resolve all SHAs
/// in a single batched storage call.
pub async fn hydrate_blame_results(input: HydrateInputs<'_>) -> Result<HydratedBlame> {
    let HydrateInputs {
        storage,
        blame,
        query,
        repo_id,
        git_fallback,
        ignore,
    } = input;
    let mut withheld = ignore.is_ignored(&query.file);
    let super::Blame {
        ranges: blame_ranges,
        uncommitted_lines,
    } = blame;
    // Derive the clamped range and line totals from the blame output.
    let queried = || {
        blame_ranges
            .iter()
            .flat_map(|r| &r.lines)
            .chain(&uncommitted_lines)
    };
    let lines_total = queried().count() as u32;
    let clamped_start = queried().min().copied().unwrap_or(query.line_start);
    let clamped_end = queried().max().copied().unwrap_or(query.line_end);
    let commits_total = blame_ranges.len();
    let shallow_note = shallow_note(&blame_ranges);

    // Batch-resolve all unique SHAs in one storage round-trip.
    let shas: Vec<String> = blame_ranges.iter().map(|r| r.commit_sha.clone()).collect();
    let commit_map = storage.get_commits_by_sha(repo_id, &shas).await?;

    let mut hits: Vec<ExplainHit> = Vec::with_capacity(blame_ranges.len());
    let mut skipped_shas: Vec<String> = Vec::new();
    let mut fallback_shas: Vec<String> = Vec::new();
    let mut lines_attributed_indexed: u32 = 0;

    for r in blame_ranges {
        let provenance = if r.shallow_boundary {
            Provenance::Inferred
        } else {
            Provenance::Exact
        };
        match commit_map.get(&r.commit_sha) {
            Some(cm) => {
                lines_attributed_indexed += r.lines.len() as u32;
                let (excerpt, truncated) = if query.include_diff {
                    let hunks = storage
                        .get_hunks_for_file_in_commit(repo_id, &cm.commit_sha, &query.file)
                        .await?;
                    let shown: Vec<&str> = hunks
                        .iter()
                        .filter(|h| !ignore.is_hunk_ignored(&query.file, &h.diff_text))
                        .map(|h| h.diff_text.as_str())
                        .collect();
                    withheld |= shown.len() < hunks.len();
                    truncate_diff(&redact(&shown.join("\n")), DIFF_EXCERPT_MAX_LINES)
                } else {
                    (String::new(), false)
                };
                let date = DateTime::<Utc>::from_timestamp(cm.ts, 0)
                    .map(|d| d.to_rfc3339())
                    .unwrap_or_default();
                hits.push(ExplainHit {
                    commit_sha: cm.commit_sha.clone(),
                    commit_message: redact(&cm.message).into_owned(),
                    commit_author: cm.author.clone(),
                    commit_date: date,
                    blame_lines: r.lines,
                    file_path: query.file.clone(),
                    diff_excerpt: excerpt,
                    diff_truncated: truncated,
                    provenance,
                });
            }
            None => {
                let meta = match git_fallback {
                    Some(lookup) => lookup_or_none(lookup, &r.commit_sha).await,
                    None => None,
                };
                let Some(cm) = meta else {
                    tracing::debug!(
                        sha = %r.commit_sha,
                        "hydrate_blame_results: skipping unindexed commit"
                    );
                    skipped_shas.push(r.commit_sha);
                    continue;
                };
                lines_attributed_indexed += r.lines.len() as u32;
                fallback_shas.push(r.commit_sha.clone());
                hits.push(ExplainHit {
                    commit_sha: r.commit_sha,
                    commit_message: redact_owned(cm.message),
                    commit_author: cm.author,
                    commit_date: DateTime::<Utc>::from_timestamp(cm.ts, 0)
                        .map(|d| d.to_rfc3339())
                        .unwrap_or_default(),
                    blame_lines: r.lines,
                    file_path: query.file.clone(),
                    diff_excerpt: String::new(),
                    diff_truncated: false,
                    provenance,
                });
            }
        }
    }

    let coverage = if lines_total == 0 {
        0.0
    } else {
        lines_attributed_indexed as f32 / lines_total as f32
    };
    let uncommitted = line_ranges(&uncommitted_lines);
    let notes: Vec<String> = [
        uncommitted_note(uncommitted_lines.len(), &uncommitted),
        shallow_note,
        build_limitation(
            lines_total,
            &skipped_shas,
            &fallback_shas,
            clamped_start,
            clamped_end,
        ),
        (withheld && query.include_diff).then(|| {
            "diff excerpts withheld: the file, or the one it was renamed from, \
             matches ohara's ignore rules"
                .to_string()
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    let limitation = (!notes.is_empty()).then(|| notes.join("; "));

    let (related_commits, enrichment_limitation) = if !query.include_related {
        (Vec::new(), None)
    } else if hits.is_empty() {
        (
            Vec::new(),
            Some("no indexed blame anchors — no contextual neighbours available".into()),
        )
    } else {
        collect_related_commits(storage, repo_id, &query.file, &hits).await?
    };

    Ok(HydratedBlame {
        hits,
        coverage,
        commits_total,
        uncommitted_lines: uncommitted,
        limitation,
        enrichment_limitation,
        related_commits,
        clamped_range: (clamped_start, clamped_end),
    })
}

/// Ask the git fallback for one SHA; lookup errors are logged and treated
/// as "not found" so one bad object cannot fail the whole query.
async fn lookup_or_none(
    lookup: &dyn super::CommitLookup,
    sha: &str,
) -> Option<crate::types::CommitMeta> {
    match lookup.commit_meta(sha).await {
        Ok(meta) => meta,
        Err(e) => {
            tracing::warn!(sha = %sha, error = %e, "git fallback lookup failed");
            None
        }
    }
}

/// Build the `_meta.limitation` string from blame statistics. When both
/// skipped (unresolvable) and git-fallback SHAs occur, the two messages
/// are joined with `"; "`, skipped message first.
pub(crate) fn build_limitation(
    total: u32,
    skipped: &[String],
    fallback: &[String],
    clamped_start: u32,
    clamped_end: u32,
) -> Option<String> {
    if total == 0 {
        return Some(
            "blame returned no attributable lines \
             (file missing from the working tree, or empty range)"
                .into(),
        );
    }
    let mut parts: Vec<String> = Vec::new();
    if !skipped.is_empty() {
        let n = skipped.len();
        let preview: Vec<&str> = skipped.iter().take(3).map(String::as_str).collect();
        let suffix = if n > preview.len() {
            format!(" (+{} more)", n - preview.len())
        } else {
            String::new()
        };
        parts.push(format!(
            "{n} commit(s) older than the local index watermark were skipped: \
             [{}]{}; range covered: {clamped_start}..={clamped_end}",
            preview.join(", "),
            suffix,
        ));
    }
    if !fallback.is_empty() {
        let short: Vec<&str> = fallback.iter().map(|s| &s[..s.len().min(7)]).collect();
        parts.push(format!(
            "{} commit(s) not yet indexed: metadata from git, no diff excerpt ({})",
            fallback.len(),
            short.join(", "),
        ));
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("; "))
}

/// Collapse sorted line numbers into inclusive `(first, last)` ranges.
fn line_ranges(lines: &[u32]) -> Vec<(u32, u32)> {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for &line in lines {
        match ranges.last_mut() {
            Some((_, last)) if *last + 1 == line => *last = line,
            _ => ranges.push((line, line)),
        }
    }
    ranges
}

fn uncommitted_note(count: usize, ranges: &[(u32, u32)]) -> Option<String> {
    if count == 0 {
        return None;
    }
    let mut shown: Vec<String> = ranges
        .iter()
        .take(3)
        .map(|&(first, last)| match first == last {
            true => first.to_string(),
            false => format!("{first}-{last}"),
        })
        .collect();
    if ranges.len() > shown.len() {
        shown.push("...".into());
    }
    Some(format!(
        "{count} line(s) are uncommitted and attributed to no commit (lines {})",
        shown.join(", "),
    ))
}

fn shallow_note(ranges: &[super::BlameRange]) -> Option<String> {
    let boundary = ranges.iter().filter(|r| r.shallow_boundary);
    let lines: usize = boundary.clone().map(|r| r.lines.len()).sum();
    if lines == 0 {
        return None;
    }
    let short: Vec<&str> = boundary
        .take(3)
        .map(|r| &r.commit_sha[..r.commit_sha.len().min(7)])
        .collect();
    Some(format!(
        "shallow clone: {lines} line(s) stop at its oldest commit(s) ({}) and may be \
         older, so they are INFERRED, not EXACT; run `git fetch --unshallow`",
        short.join(", "),
    ))
}

/// Plan 12 Task 3.2 logic, now living in `hydrator.rs`.
///
/// Collects contextual neighbours per blame anchor. Per-anchor limits
/// (2 before / 2 after) and overall dedup-by-sha keep the response
/// payload bounded. Returns `(related, enrichment_limitation)`.
pub(crate) async fn collect_related_commits(
    storage: &dyn StorageExplain,
    repo_id: &RepoId,
    file: &str,
    hits: &[ExplainHit],
) -> Result<(Vec<RelatedCommit>, Option<String>)> {
    use std::collections::BTreeSet;
    const NEIGHBOURS_BEFORE: u8 = 2;
    const NEIGHBOURS_AFTER: u8 = 2;

    let anchor_shas: BTreeSet<&str> = hits.iter().map(|h| h.commit_sha.as_str()).collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<RelatedCommit> = Vec::new();

    for hit in hits {
        let neighbours = storage
            .get_neighboring_file_commits(
                repo_id,
                file,
                &hit.commit_sha,
                NEIGHBOURS_BEFORE,
                NEIGHBOURS_AFTER,
            )
            .await?;
        for (touched, cm) in neighbours {
            if anchor_shas.contains(cm.commit_sha.as_str()) {
                continue;
            }
            if !seen.insert(cm.commit_sha.clone()) {
                continue;
            }
            let date = DateTime::<Utc>::from_timestamp(cm.ts, 0)
                .map(|d| d.to_rfc3339())
                .unwrap_or_default();
            out.push(RelatedCommit {
                commit_sha: cm.commit_sha,
                commit_message: redact_owned(cm.message),
                commit_author: cm.author,
                commit_date: date,
                touched_hunks: touched,
                provenance: Provenance::Inferred,
            });
        }
    }
    Ok((out, None))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::explain::{BlameRange, ExplainQuery};
    use crate::types::{CommitMeta, Hunk, RepoId};
    use async_trait::async_trait;
    use std::collections::HashMap;

    /// Minimal storage fake: knows about two commits, no hunks (diff
    /// excerpt path skipped by include_diff=false).
    struct TwoCommitStorage {
        commits: HashMap<String, CommitMeta>,
    }

    impl TwoCommitStorage {
        fn with(pairs: &[(&str, i64, &str)]) -> Self {
            let mut commits = HashMap::new();
            for &(sha, ts, msg) in pairs {
                commits.insert(
                    sha.to_string(),
                    CommitMeta {
                        commit_sha: sha.into(),
                        parent_sha: None,
                        is_merge: false,
                        author: None,
                        ts,
                        message: msg.into(),
                    },
                );
            }
            Self { commits }
        }
    }

    #[async_trait]
    impl crate::storage::StorageExplain for TwoCommitStorage {
        async fn get_commit(&self, _: &RepoId, sha: &str) -> crate::Result<Option<CommitMeta>> {
            Ok(self.commits.get(sha).cloned())
        }

        async fn get_hunks_for_file_in_commit(
            &self,
            _: &RepoId,
            _: &str,
            _: &str,
        ) -> crate::Result<Vec<Hunk>> {
            Ok(Vec::new()) // include_diff=false, so never called
        }

        async fn get_neighboring_file_commits(
            &self,
            _: &RepoId,
            _: &str,
            _: &str,
            _: u8,
            _: u8,
        ) -> crate::Result<Vec<(u32, CommitMeta)>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn hydrate_blame_results_returns_two_hits_and_full_coverage() {
        // Plan 21 Task C.2: synthetic Vec<BlameRange> covering 2 SHAs
        // (both indexed) → hits.len() == 2, coverage == 1.0, no limitation.
        let storage = TwoCommitStorage::with(&[
            ("sha1", 1_000, "first commit"),
            ("sha2", 2_000, "second commit"),
        ]);
        let ranges = vec![
            BlameRange {
                commit_sha: "sha1".into(),
                lines: vec![1, 2],
                shallow_boundary: false,
            },
            BlameRange {
                commit_sha: "sha2".into(),
                lines: vec![3, 4],
                shallow_boundary: false,
            },
        ];
        let query = ExplainQuery {
            file: "src/a.rs".into(),
            line_start: 1,
            line_end: 4,
            k: 5,
            include_diff: false,
            include_related: false,
        };
        let repo_id = RepoId::from_parts("aaa", "/r");
        let h = hydrate_blame_results(HydrateInputs {
            storage: &storage,
            blame: crate::explain::Blame {
                ranges,
                uncommitted_lines: Vec::new(),
            },
            query: &query,
            repo_id: &repo_id,
            git_fallback: None,
            ignore: &crate::LayeredIgnore::builtins_only(),
        })
        .await
        .unwrap();

        assert_eq!(h.hits.len(), 2);
        assert!(
            (h.coverage - 1.0_f32).abs() < 1e-6,
            "full coverage when all SHAs are indexed"
        );
        assert!(
            h.limitation.is_none(),
            "no limitation when nothing is skipped"
        );
        assert!(h.enrichment_limitation.is_none());
    }

    #[tokio::test]
    async fn hydrate_blame_results_partial_coverage_sets_limitation() {
        // One SHA indexed, one not — coverage 0.5, limitation present.
        let storage = TwoCommitStorage::with(&[("known", 1_000, "known")]);
        let ranges = vec![
            BlameRange {
                commit_sha: "known".into(),
                lines: vec![1, 2],
                shallow_boundary: false,
            },
            BlameRange {
                commit_sha: "unknown".into(),
                lines: vec![3, 4],
                shallow_boundary: false,
            },
        ];
        let query = ExplainQuery {
            file: "src/a.rs".into(),
            line_start: 1,
            line_end: 4,
            k: 5,
            include_diff: false,
            include_related: false,
        };
        let repo_id = RepoId::from_parts("aaa", "/r");
        let h = hydrate_blame_results(HydrateInputs {
            storage: &storage,
            blame: crate::explain::Blame {
                ranges,
                uncommitted_lines: Vec::new(),
            },
            query: &query,
            repo_id: &repo_id,
            git_fallback: None,
            ignore: &crate::LayeredIgnore::builtins_only(),
        })
        .await
        .unwrap();

        assert_eq!(h.hits.len(), 1);
        assert!(
            (h.coverage - 0.5_f32).abs() < 1e-6,
            "half the lines are indexed"
        );
        assert!(h.limitation.is_some());
    }
}
