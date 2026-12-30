//! Symbol persistence + BM25 lookup over `fts_symbol_name`.
//!
//! Persists each `Symbol` to the `symbol` table and mirrors it into the
//! `fts_symbol_name` virtual table so the BM25-by-symbol-name retrieval
//! lane has rows to match against. `Symbol::sibling_names` is serialized
//! as JSON so the FTS row indexes the merged-sibling names produced by
//! the AST sibling-merge chunker.

use anyhow::Result;
use ohara_core::storage::HunkHit;
use ohara_core::types::{Symbol, SymbolKind};
use rusqlite::{params, Connection};

use crate::codec::row_codec::upsert_file_path;
use crate::tables::hunk_hit::{bm25_similarity, ranked_hits, HitFilter};

/// Persist a single `Symbol` to the `symbol` table and mirror it into
/// the `fts_symbol_name` virtual table. Caller owns the transaction.
fn put_one(tx: &rusqlite::Transaction<'_>, fp_id: i64, s: &Symbol) -> Result<()> {
    // Serialize the sibling names produced by the AST chunker (Track C).
    // For single-symbol chunks this is "[]", matching the SQL default.
    let sibling_json = serde_json::to_string(&s.sibling_names)?;
    tx.execute(
        "INSERT INTO symbol (file_path_id, kind, name, qualified_name,
                             span_start, span_end, blob_sha, source_text,
                             sibling_names)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            fp_id,
            symbol_kind_to_str(&s.kind),
            &s.name,
            &s.qualified_name,
            s.span_start as i64,
            s.span_end as i64,
            &s.blob_sha,
            &s.source_text,
            sibling_json,
        ],
    )?;
    let symbol_id: i64 = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO fts_symbol_name (symbol_id, kind, name, sibling_names)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            symbol_id,
            symbol_kind_to_str(&s.kind),
            &s.name,
            sibling_json,
        ],
    )?;
    Ok(())
}

/// Replace HEAD-frame symbols for a repo. The `symbol` table holds only
/// the latest HEAD snapshot — historical symbols are never kept — so
/// every call atomically clears existing rows (and their FTS5 + vec
/// mirrors) before inserting the new set. Without this, every regular
/// `ohara index` (and every post-commit hook fire) would append a
/// fresh duplicate set, causing the table to grow linearly with index
/// runs.
pub fn replace_all(c: &mut Connection, symbols: &[Symbol]) -> Result<()> {
    let tx = c.transaction()?;
    replace_all_tx(&tx, symbols)?;
    tx.commit()?;
    Ok(())
}

/// [`replace_all`] inside the caller's transaction, so the caller can
/// write the snapshot's provenance atomically with it.
pub fn replace_all_tx(tx: &rusqlite::Transaction<'_>, symbols: &[Symbol]) -> Result<()> {
    // Clear stale HEAD symbols + their mirrors first. Order matters:
    // FTS5 + vec virtual tables hold rowid references into `symbol`,
    // so they're cleared before the parent rows.
    tx.execute("DELETE FROM fts_symbol", [])?;
    tx.execute("DELETE FROM fts_symbol_name", [])?;
    tx.execute("DELETE FROM vec_symbol", [])?;
    tx.execute("DELETE FROM symbol", [])?;
    for s in symbols {
        let fp_id = upsert_file_path(tx, &s.file_path, Some(&s.language))?;
        put_one(tx, fp_id, s)?;
    }
    Ok(())
}

/// Every symbol name in the HEAD snapshot, sorted by name.
pub fn names(c: &mut Connection) -> Result<Vec<String>> {
    let mut stmt = c.prepare("SELECT name FROM symbol ORDER BY name")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
}

/// BM25 over `fts_symbol_name`, joined to every hunk that touched the
/// matched symbol's file, so we return the same `HunkHit` shape as the
/// dense vector lane.
pub fn bm25_by_name(
    c: &Connection,
    query: &str,
    k: u8,
    language: Option<&str>,
    since_unix: Option<i64>,
) -> Result<Vec<HunkHit>> {
    let Some(match_query) = crate::tables::hunk::fts5_match_query(query) else {
        return Ok(Vec::new());
    };
    let filter = HitFilter {
        language,
        since_unix,
    };
    let ranked_sql = build_ranked_sql(filter);
    ranked_hits(
        c,
        &ranked_sql,
        &[(":query", &match_query)],
        k,
        filter,
        bm25_similarity,
    )
}

/// Build the ranking half of the BM25-by-symbol-name lane. Extracted so
/// unit tests can pin invariants of the query (LIMIT clause, clause
/// ordering, the `PARTITION BY h.id` that guarantees distinct-hunk
/// semantics) without having to construct an FTS5 fixture for every
/// assertion.
///
/// SQLite's `bm25()` carries a hard restriction: it errors with "unable
/// to use function bm25 in the requested context" if its return value
/// is consumed by **any** aggregate function (`MIN`, `SUM`, …) — even
/// across a subquery or CTE boundary. We can't just write
/// `MIN(bm25(...)) GROUP BY hunk_id`. We can, however, expose the
/// per-symbol score through a CTE and reduce-by-hunk with a window
/// function, since the value flows through `ROW_NUMBER()` rather than
/// being aggregated. The pipeline is:
///
///   1. `per_symbol` — `SELECT bm25(fts_symbol_name) ...` directly
///      against the virtual table. One row per matched symbol.
///   2. `per_hunk` — `JOIN hunk h ON h.file_path_id = ...`, expose
///      `ROW_NUMBER() OVER (PARTITION BY h.id ORDER BY rank_score ASC)`.
///      Row 1 of every partition is the best-scoring symbol for that
///      hunk. Only ids and scores: one symbol of a hot file fans out to
///      every hunk in that file's history.
///   3. Outer `SELECT ... WHERE rn = 1 ORDER BY rank_score ASC LIMIT :k`
///      — distinct by hunk, sorted, truncated. LIMIT bounds distinct
///      hunks, not raw fan-out rows (issue #57).
fn build_ranked_sql(filter: HitFilter<'_>) -> String {
    let (joins, conditions) = (filter.joins(), filter.conditions());
    format!(
        "WITH per_symbol AS (
             SELECT sym.file_path_id AS file_path_id,
                    bm25(fts_symbol_name) AS rank_score
             FROM fts_symbol_name
             JOIN symbol sym ON sym.id = fts_symbol_name.symbol_id
             WHERE fts_symbol_name MATCH :query
         ),
         per_hunk AS (
             SELECT h.id AS hunk_id,
                    per_symbol.rank_score AS rank_score,
                    ROW_NUMBER() OVER (
                        PARTITION BY h.id ORDER BY per_symbol.rank_score ASC
                    ) AS rn
             FROM per_symbol
             JOIN hunk h ON h.file_path_id = per_symbol.file_path_id
             {joins}
             WHERE 1=1 {conditions}
         )
         SELECT hunk_id, rank_score, 0 AS tie
         FROM per_hunk
         WHERE rn = 1
         ORDER BY rank_score ASC, hunk_id ASC
         LIMIT :k"
    )
}

fn symbol_kind_to_str(k: &SymbolKind) -> &'static str {
    match k {
        SymbolKind::Function => "function",
        SymbolKind::Method => "method",
        SymbolKind::Class => "class",
        SymbolKind::Const => "const",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNFILTERED: HitFilter<'static> = HitFilter {
        language: None,
        since_unix: None,
    };

    /// Issue #57: the BM25-by-symbol-name SQL **MUST** carry a `LIMIT`
    /// clause. Without it, SQLite's `TEMP B-TREE FOR ORDER BY`
    /// materialises the full hunk-fan-out before Rust's
    /// dedup-by-first-seen ever sees a row (thousands of rows for
    /// hot-file queries). Pinning the literal in this regression
    /// test catches future edits that drop the bound.
    #[test]
    fn bm25_sql_contains_limit_clause() {
        let sql = build_ranked_sql(UNFILTERED);
        assert!(
            sql.contains("LIMIT"),
            "BM25-by-symbol-name SQL must include a LIMIT clause to bound \
             the temp B-tree fan-out (issue #57); got:\n{sql}"
        );
    }

    /// Issue #57: the LIMIT must be applied **after** `ORDER BY` so the
    /// rows we keep are the best-scoring ones, not an arbitrary
    /// fan-out prefix. Pin the textual order so a future refactor
    /// can't accidentally swap them.
    #[test]
    fn bm25_sql_orders_before_limit() {
        let sql = build_ranked_sql(UNFILTERED);
        let order_idx = sql.find("ORDER BY").expect("SQL contains ORDER BY clause");
        let limit_idx = sql.find("LIMIT").expect("SQL contains LIMIT clause");
        assert!(
            order_idx < limit_idx,
            "ORDER BY must precede LIMIT so SQLite returns the top-scoring \
             rows; got order_idx={order_idx} limit_idx={limit_idx}\nSQL:\n{sql}"
        );
    }

    /// Issue #57 follow-up: distinct-hunk selection MUST happen at the
    /// SQL level. `MIN(bm25(...))` is rejected by SQLite ("unable to
    /// use function bm25 in the requested context") so we use a
    /// `ROW_NUMBER() OVER (PARTITION BY h.id ORDER BY rank_score)`
    /// window with a `WHERE rn = 1` filter — equivalent to MIN-by-hunk
    /// without invoking an aggregate over `bm25()`. Without this
    /// distinct-by-SQL step, the LIMIT clause bounds raw join fan-out:
    /// many symbols matching the same hunk take LIMIT rows
    /// ahead of genuinely distinct hunks, and the lane silently
    /// returns fewer distinct hits than `k`.
    #[test]
    fn bm25_sql_partitions_distinct_by_hunk_id() {
        let sql = build_ranked_sql(UNFILTERED);
        assert!(
            sql.contains("PARTITION BY h.id"),
            "BM25-by-symbol-name SQL must select one row per hunk via \
             ROW_NUMBER() OVER (PARTITION BY h.id ...) so LIMIT bounds \
             distinct hunks (issue #57 follow-up); got:\n{sql}"
        );
        assert!(
            sql.contains("rn = 1"),
            "BM25-by-symbol-name SQL must filter the per-hunk window \
             to rn=1 (the best-scoring symbol for each hunk); got:\n{sql}"
        );
    }
}
