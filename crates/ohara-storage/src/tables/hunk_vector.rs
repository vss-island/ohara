//! Nearest-hunk search over embeddings.
//!
//! Two steps. [`shortlist`] scans `hunk_vector_i8`, an 8-bit copy of every
//! embedding, for the closest candidates; [`nearest`] orders those by the
//! exact distance to the stored float vector. sqlite-vec's own `MATCH`
//! scan spends its time per row whatever the vector format and runs on one
//! thread, so it is not used here. The scan still visits every hunk, but
//! cheaply, and [`scan_ranges`] splits it across connections.

use anyhow::{ensure, Context, Result};
use ohara_core::storage::HunkHit;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::BinaryHeap;

use crate::codec::vec_codec::vec_to_bytes;
use crate::tables::hunk_hit::{ranked_hits, HitFilter};

/// Candidates kept per requested hit. Rounding to 8 bits reorders close
/// neighbours, so the shortlist must be longer than `k`; the margin keeps
/// every true top-`k` hit in practice (see `docs-book`, storage).
const OVERSAMPLE: usize = 4;

/// Hunk ids one scan should cover at least; fewer are not worth a second
/// connection.
const MIN_IDS_PER_SCAN: i64 = 10_000;

/// Inclusive range of hunk ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IdRange {
    first: i64,
    last: i64,
}

/// A shortlisted hunk; ordered by 8-bit distance, then id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Candidate {
    distance: i32,
    hunk_id: i64,
}

/// Whether [`fill_missing`] has work to do. Normally one lookup in an
/// empty table.
pub(crate) fn has_missing(c: &Connection) -> Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM hunk_vector_pending)";
    Ok(c.prepare_cached(sql)?.query_row([], |r| r.get(0))?)
}

/// Add the 8-bit copies that an older ohara process left out, and return
/// how many. Triggers take the filled hunks off the pending list.
pub(crate) fn fill_missing(c: &Connection) -> Result<usize> {
    Ok(c.execute(
        "INSERT OR IGNORE INTO hunk_vector_i8 (hunk_id, emb)
         SELECT v.hunk_id, vec_quantize_int8(v.diff_emb, 'unit')
         FROM hunk_vector_pending p
         CROSS JOIN vec_hunk v ON v.hunk_id = p.hunk_id",
        [],
    )?)
}

/// Split the stored hunk ids into at most `max_scans` ranges.
pub(crate) fn scan_ranges(c: &Connection, max_scans: usize) -> Result<Vec<IdRange>> {
    let bound = |sql: &str| -> Result<Option<i64>> {
        Ok(c.prepare_cached(sql)?
            .query_row([], |r| r.get(0))
            .optional()?)
    };
    let first = bound("SELECT hunk_id FROM hunk_vector_i8 ORDER BY hunk_id ASC LIMIT 1")?;
    let last = bound("SELECT hunk_id FROM hunk_vector_i8 ORDER BY hunk_id DESC LIMIT 1")?;
    let (Some(first), Some(last)) = (first, last) else {
        return Ok(Vec::new());
    };
    Ok(split(IdRange { first, last }, max_scans))
}

fn split(all: IdRange, max_parts: usize) -> Vec<IdRange> {
    let ids = all.last - all.first + 1;
    let max_parts = i64::try_from(max_parts).unwrap_or(i64::MAX);
    let parts = (ids / MIN_IDS_PER_SCAN).clamp(1, max_parts.max(1));
    let width = ids / parts;
    (0..parts)
        .map(|part| IdRange {
            first: all.first + part * width,
            last: match part + 1 == parts {
                true => all.last,
                false => all.first + (part + 1) * width - 1,
            },
        })
        .collect()
}

/// The best [`OVERSAMPLE`]` * k` candidates of `range`, in no order.
pub(crate) fn shortlist(
    c: &Connection,
    query_emb: &[f32],
    k: u8,
    range: IdRange,
) -> Result<Vec<Candidate>> {
    let keep = usize::from(k) * OVERSAMPLE;
    if keep == 0 {
        return Ok(Vec::new());
    }
    // The query goes through the same SQL function as the stored rows.
    let query: Vec<u8> = c
        .prepare_cached("SELECT vec_quantize_int8(?1, 'unit')")?
        .query_row(params![vec_to_bytes(query_emb)], |r| r.get(0))?;

    let mut stmt = c.prepare_cached(
        "SELECT hunk_id, emb FROM hunk_vector_i8 WHERE hunk_id BETWEEN ?1 AND ?2",
    )?;
    let mut rows = stmt.query(params![range.first, range.last])?;
    // Max-heap: the worst candidate kept is on top.
    let mut best: BinaryHeap<Candidate> = BinaryHeap::with_capacity(keep + 1);
    while let Some(row) = rows.next()? {
        let hunk_id: i64 = row.get(0)?;
        let stored = row.get_ref(1)?.as_blob().context("hunk_vector_i8.emb")?;
        ensure!(
            stored.len() == query.len(),
            "hunk {hunk_id} has a {}-dimension vector, the query has {}",
            stored.len(),
            query.len()
        );
        let candidate = Candidate {
            distance: squared_distance(stored, &query),
            hunk_id,
        };
        if best.len() == keep && best.peek().is_some_and(|worst| *worst <= candidate) {
            continue;
        }
        best.push(candidate);
        if best.len() > keep {
            best.pop();
        }
    }
    Ok(best.into_vec())
}

/// Squared L2 distance of two equally long signed 8-bit vectors. Written
/// so the compiler can vectorize it.
fn squared_distance(a: &[u8], b: &[u8]) -> i32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| {
            // 16-bit differences let it multiply and add in one instruction.
            let difference = i32::from(i16::from(*x as i8) - i16::from(*y as i8));
            difference * difference
        })
        .sum()
}

/// Order the shortlists of all ranges by exact distance and load the best
/// `k` hunks. `filter` applies after the cut to `k`, so a filtered search
/// can return fewer.
pub(crate) fn nearest(
    c: &Connection,
    query_emb: &[f32],
    k: u8,
    mut candidates: Vec<Candidate>,
    filter: HitFilter<'_>,
) -> Result<Vec<HunkHit>> {
    let keep = usize::from(k) * OVERSAMPLE;
    candidates.sort_unstable();
    candidates.truncate(keep);
    let ids: Vec<i64> = candidates.iter().map(|c| c.hunk_id).collect();
    let ids = serde_json::to_string(&ids)?;
    let query = vec_to_bytes(query_emb);

    let (joins, conditions) = (filter.joins(), filter.conditions());
    // CROSS JOIN pins the loop order: SQLite cannot tell that the shortlist
    // is tiny and might scan the big table on the right instead.
    let ranked_sql = format!(
        "SELECT top.hunk_id, top.distance, 0
         FROM (SELECT v.hunk_id AS hunk_id,
                      vec_distance_l2(v.diff_emb, :query) AS distance
               FROM json_each(:ids) candidate
               CROSS JOIN vec_hunk v ON v.hunk_id = candidate.value
               ORDER BY distance ASC, v.hunk_id ASC
               LIMIT :k) top
         CROSS JOIN hunk h ON h.id = top.hunk_id
         {joins}
         WHERE 1=1 {conditions}"
    );
    // Smaller distance is closer; map to "larger is better".
    ranked_hits(
        c,
        &ranked_sql,
        &[(":query", &query), (":ids", &ids)],
        k,
        filter,
        |distance| 1.0 / (1.0 + distance as f32),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::pool::{apply_pragmas, load_vec_extension, register_vec_auto_extension};
    use crate::tables::{commit, hunk};
    use ohara_core::storage::{CommitRecord, HunkRecord};
    use ohara_core::types::{ChangeKind, CommitMeta, Hunk};

    /// Deterministic unit vector with small, signed components.
    fn unit_vector(seed: u64) -> Vec<f32> {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let raw: Vec<f32> = (0..384)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 40) as f32 / (1u64 << 24) as f32 - 0.5
            })
            .collect();
        let norm = raw.iter().map(|x| x * x).sum::<f32>().sqrt();
        raw.into_iter().map(|x| x / norm).collect()
    }

    /// One commit with `n` hunks; hunk `i` (id `i`, from 1) has vector `i`.
    fn index_with(n: u64) -> Connection {
        register_vec_auto_extension().unwrap();
        let mut c = Connection::open_in_memory().unwrap();
        apply_pragmas(&c).unwrap();
        load_vec_extension(&c).unwrap();
        crate::migrations::run(&mut c).unwrap();
        let meta = CommitMeta {
            commit_sha: "c1".into(),
            parent_sha: None,
            is_merge: false,
            author: None,
            ts: 1,
            message: "m".into(),
        };
        let record = CommitRecord {
            meta,
            message_emb: vec![0.0; 384],
            ulid: String::new(),
        };
        commit::put(&mut c, &record).unwrap();
        let records: Vec<HunkRecord> = (1..=n)
            .map(|i| {
                let hunk = Hunk {
                    commit_sha: "c1".into(),
                    file_path: format!("f{i}.rs"),
                    language: Some(if i % 2 == 0 { "rust" } else { "python" }.into()),
                    change_kind: ChangeKind::Added,
                    diff_text: format!("+{i}"),
                };
                HunkRecord::legacy(hunk, unit_vector(i))
            })
            .collect();
        hunk::put_many(&mut c, &records).unwrap();
        c
    }

    fn search(c: &Connection, query: &[f32], k: u8, ranges: &[IdRange]) -> Vec<(i64, f32)> {
        let filter = HitFilter {
            language: None,
            since_unix: None,
        };
        let candidates = ranges
            .iter()
            .flat_map(|r| shortlist(c, query, k, *r).unwrap())
            .collect();
        nearest(c, query, k, candidates, filter)
            .unwrap()
            .into_iter()
            .map(|h| (h.hunk_id, h.similarity))
            .collect()
    }

    #[test]
    fn matches_the_exact_sqlite_vec_search_whole_or_in_ranges() {
        let c = index_with(2_000);
        let whole = scan_ranges(&c, 8).unwrap();
        assert_eq!(
            whole,
            [IdRange {
                first: 1,
                last: 2_000
            }]
        );
        let parts =
            [(1, 700), (701, 701), (702, 2_000)].map(|(first, last)| IdRange { first, last });
        for seed in 10_000..10_010 {
            let query = unit_vector(seed);
            let mut stmt = c
                .prepare(
                    "SELECT hunk_id, distance FROM vec_hunk
                     WHERE diff_emb MATCH ?1 AND k = 50 ORDER BY distance",
                )
                .unwrap();
            let exact: Vec<(i64, f32)> = stmt
                .query_map(params![vec_to_bytes(&query)], |r| {
                    let distance: f32 = r.get(1)?;
                    Ok((r.get(0)?, 1.0 / (1.0 + distance)))
                })
                .unwrap()
                .map(std::result::Result::unwrap)
                .collect();
            for ranges in [&whole[..], &parts[..]] {
                let got = search(&c, &query, 50, ranges);
                assert_eq!(got.len(), exact.len());
                for (g, e) in got.iter().zip(&exact) {
                    assert_eq!(g.0, e.0, "seed {seed}");
                    assert!((g.1 - e.1).abs() < 1e-5);
                }
            }
        }
    }

    #[test]
    fn filter_applies_after_the_cut_to_k() {
        let c = index_with(40);
        let query = unit_vector(6);
        let candidates = shortlist(&c, &query, 1, IdRange { first: 1, last: 40 }).unwrap();
        for (language, want) in [("rust", vec![6]), ("python", vec![])] {
            let filter = HitFilter {
                language: Some(language),
                since_unix: None,
            };
            let hits = nearest(&c, &query, 1, candidates.clone(), filter).unwrap();
            let ids: Vec<i64> = hits.iter().map(|h| h.hunk_id).collect();
            assert_eq!(ids, want, "{language}");
        }
    }

    #[test]
    fn wrong_dimension_is_an_error_and_an_empty_index_has_no_ranges() {
        let c = index_with(3);
        let range = IdRange { first: 1, last: 3 };
        let err = shortlist(&c, &[0.5; 8], 5, range).unwrap_err();
        assert!(err.to_string().contains("384-dimension"), "{err}");
        assert!(scan_ranges(&index_with(0), 4).unwrap().is_empty());
    }

    #[test]
    fn split_covers_every_id_once() {
        for (first, last, max) in [(1, 1, 4), (5, 45_678, 4), (1, 1_000_003, 7), (9, 30_000, 0)] {
            let parts = split(IdRange { first, last }, max);
            assert!(parts.len() <= max.max(1));
            assert_eq!(parts[0].first, first);
            assert_eq!(parts[parts.len() - 1].last, last);
            for pair in parts.windows(2) {
                assert_eq!(pair[0].last + 1, pair[1].first);
            }
        }
        assert_eq!(
            split(
                IdRange {
                    first: 1,
                    last: 45_000
                },
                8
            )
            .len(),
            4
        );
    }
}
