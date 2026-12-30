//! Shared tail of the ranked retrieval lanes: pick the best hunks first,
//! then load their rows.
//!
//! A common search term matches a large share of a long history. Selecting
//! `diff_text` and the commit message next to the score makes SQLite read
//! and sort that text for every match just to keep `k` rows. Each lane
//! instead supplies a query that ranks bare hunk ids, and [`ranked_hits`]
//! joins the full rows onto the `k` survivors only.

use anyhow::Result;
use ohara_core::storage::HunkHit;
use ohara_core::types::{CommitMeta, Hunk};
use rusqlite::{Connection, ToSql};
use std::collections::HashSet;

use crate::codec::row_codec::str_to_change_kind;

/// Optional narrowing every lane supports.
#[derive(Clone, Copy)]
pub(crate) struct HitFilter<'a> {
    pub(crate) language: Option<&'a str>,
    pub(crate) since_unix: Option<i64>,
}

impl HitFilter<'_> {
    /// Joins the filter needs on top of a `hunk h`; empty when unfiltered,
    /// so an unfiltered lane never touches those tables while ranking.
    pub(crate) fn joins(&self) -> String {
        let language = self
            .language
            .map(|_| "JOIN file_path fp ON fp.id = h.file_path_id ");
        let since = self
            .since_unix
            .map(|_| "JOIN commit_record cr ON cr.sha = h.commit_sha ");
        [language, since].into_iter().flatten().collect()
    }

    /// `AND …` conditions matching [`Self::joins`].
    pub(crate) fn conditions(&self) -> String {
        let language = self.language.map(|_| "AND fp.language = :lang ");
        let since = self.since_unix.map(|_| "AND cr.ts >= :ts ");
        [language, since].into_iter().flatten().collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.language.is_none() && self.since_unix.is_none()
    }
}

/// Run `ranked_sql` and load the hunks it names, best first.
///
/// `ranked_sql` must return at most `:k` rows of
/// `(hunk_id, rank_score, tie)` where a smaller `(rank_score, tie)` is a
/// better match; remaining ties go to the lower hunk id. It may use
/// `query_binds`, `:k`, and `:lang` / `:ts` when `filter` sets them.
/// `similarity` maps `rank_score` to the "higher is better" score of a
/// [`HunkHit`]. A hunk ranked more than once is returned once.
pub(crate) fn ranked_hits(
    c: &Connection,
    ranked_sql: &str,
    query_binds: &[(&str, &dyn ToSql)],
    k: u8,
    filter: HitFilter<'_>,
    similarity: fn(f64) -> f32,
) -> Result<Vec<HunkHit>> {
    let sql = format!(
        "WITH ranked (hunk_id, rank_score, tie) AS MATERIALIZED ({ranked_sql})
         SELECT h.id, h.commit_sha, fp.path, fp.language, h.change_kind, h.diff_text,
                cr.parent_sha, cr.is_merge, cr.author, cr.ts, cr.message,
                ranked.rank_score
         FROM ranked
         JOIN hunk h ON h.id = ranked.hunk_id
         JOIN file_path fp ON fp.id = h.file_path_id
         JOIN commit_record cr ON cr.sha = h.commit_sha
         ORDER BY ranked.rank_score ASC, ranked.tie ASC, h.id ASC"
    );
    let k = i64::from(k);
    let mut binds: Vec<(&str, &dyn ToSql)> = query_binds.to_vec();
    binds.push((":k", &k));
    if let Some(language) = filter.language.as_ref() {
        binds.push((":lang", language));
    }
    if let Some(since) = filter.since_unix.as_ref() {
        binds.push((":ts", since));
    }

    let mut stmt = c.prepare_cached(&sql)?;
    let rows = stmt.query_map(binds.as_slice(), |row| {
        let mut hit = row_to_hit(row)?;
        hit.similarity = similarity(row.get(11)?);
        Ok(hit)
    })?;
    let mut seen: HashSet<i64> = HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        let hit = row?;
        if seen.insert(hit.hunk_id) {
            out.push(hit);
        }
    }
    Ok(out)
}

/// SQLite's `bm25()` is negative, most negative best. Map it to the
/// "higher is better" shape of the vector lane. Informational: ranking is
/// done by RRF on row order, not on this number.
pub(crate) fn bm25_similarity(rank_score: f64) -> f32 {
    1.0 / (1.0 + (-rank_score) as f32)
}

/// Read columns 0..=10 of the select list in [`ranked_hits`].
fn row_to_hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<HunkHit> {
    let commit_sha: String = row.get(1)?;
    let change_kind: String = row.get(4)?;
    let change_kind = str_to_change_kind(&change_kind).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, e.into())
    })?;
    Ok(HunkHit {
        hunk_id: row.get(0)?,
        hunk: Hunk {
            commit_sha: commit_sha.clone(),
            file_path: row.get(2)?,
            language: row.get(3)?,
            change_kind,
            diff_text: row.get(5)?,
        },
        commit: CommitMeta {
            commit_sha,
            parent_sha: row.get(6)?,
            is_merge: row.get::<_, i64>(7)? != 0,
            author: row.get(8)?,
            ts: row.get(9)?,
            message: row.get(10)?,
        },
        similarity: 0.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::pool::{apply_pragmas, load_vec_extension, register_vec_auto_extension};
    use crate::tables::{commit, hunk, hunk_symbol, symbol};
    use ohara_core::storage::{CommitRecord, HunkRecord};
    use ohara_core::types::{AttributionKind, ChangeKind, HunkSymbol, Symbol, SymbolKind};

    /// Twelve one-hunk commits with identical text, alternating between a
    /// Rust and a Python file, one second apart. Hunk ids run 1..=12.
    fn alternating_history() -> Connection {
        register_vec_auto_extension().unwrap();
        let mut c = Connection::open_in_memory().unwrap();
        apply_pragmas(&c).unwrap();
        load_vec_extension(&c).unwrap();
        crate::migrations::run(&mut c).unwrap();
        for i in 1..=12i64 {
            let (path, language) = match i % 2 {
                0 => ("a.rs", "rust"),
                _ => ("b.py", "python"),
            };
            let sha = format!("{i:040x}");
            let meta = CommitMeta {
                commit_sha: sha.clone(),
                parent_sha: None,
                is_merge: false,
                author: Some("a".into()),
                ts: i,
                message: format!("commit {i}"),
            };
            let record = CommitRecord {
                meta,
                message_emb: vec![0.0; 384],
                ulid: String::new(),
            };
            commit::put(&mut c, &record).unwrap();
            let mut record = HunkRecord::legacy(
                Hunk {
                    commit_sha: sha,
                    file_path: path.into(),
                    language: Some(language.into()),
                    change_kind: ChangeKind::Modified,
                    diff_text: "+retry".into(),
                },
                vec![0.0; 384],
            );
            // Two matching symbols per hunk must still yield one hit.
            record.symbols = ["retry", "retry_all"]
                .map(|name| HunkSymbol {
                    kind: SymbolKind::Function,
                    name: name.into(),
                    qualified_name: None,
                    attribution: AttributionKind::ExactSpan,
                })
                .into();
            hunk::put_many(&mut c, &[record]).unwrap();
        }
        let symbols = [("a.rs", "rust"), ("b.py", "python")].map(|(path, language)| Symbol {
            file_path: path.into(),
            language: language.into(),
            kind: SymbolKind::Function,
            name: "retry".into(),
            qualified_name: None,
            sibling_names: vec![],
            span_start: 0,
            span_end: 1,
            blob_sha: "b".into(),
            source_text: "retry".into(),
        });
        symbol::replace_all(&mut c, &symbols).unwrap();
        c
    }

    type Lane = fn(&Connection, &str, u8, Option<&str>, Option<i64>) -> Result<Vec<HunkHit>>;

    fn ids(lane: Lane, c: &Connection, k: u8, lang: Option<&str>, since: Option<i64>) -> Vec<i64> {
        let hits = lane(c, "retry", k, lang, since).unwrap();
        for hit in &hits {
            assert_eq!(hit.commit.message, format!("commit {}", hit.hunk_id));
            assert_eq!(hit.commit.ts, hit.hunk_id);
            assert_eq!(hit.hunk.diff_text, "+retry");
        }
        hits.into_iter().map(|h| h.hunk_id).collect()
    }

    /// Filters must narrow the candidates before the lane is cut to `k`,
    /// and equally good matches must keep a stable order.
    #[test]
    fn bm25_lanes_fill_k_from_the_filtered_rows_in_insertion_order() {
        let c = alternating_history();
        for lane in [
            hunk::bm25_by_text as Lane,
            hunk::bm25_by_semantic_text,
            symbol::bm25_by_name,
        ] {
            assert_eq!(ids(lane, &c, 3, None, None), [1, 2, 3]);
            assert_eq!(ids(lane, &c, 3, Some("rust"), None), [2, 4, 6]);
            assert_eq!(ids(lane, &c, 3, None, Some(7)), [7, 8, 9]);
            assert_eq!(ids(lane, &c, 9, Some("python"), Some(7)), [7, 9, 11]);
        }
    }

    #[test]
    fn historical_symbol_lane_prefers_newest_and_returns_a_hunk_once() {
        let c = alternating_history();
        let lane = hunk_symbol::bm25_by_historical_symbol as Lane;
        // `k` bounds matched symbols; each hunk here matches twice.
        assert_eq!(ids(lane, &c, 4, None, None), [12, 11]);
        assert_eq!(ids(lane, &c, 4, Some("python"), None), [11, 9]);
        assert_eq!(ids(lane, &c, 200, Some("rust"), Some(7)), [12, 10, 8]);
    }
}
