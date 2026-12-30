-- 8-bit copy of `vec_hunk.diff_emb`, scanned to shortlist vector-search
-- candidates; the exact FLOAT[384] rows then order the shortlist.
--
-- A plain rowid table, not a vec0 one: 384-byte rows sit directly in the
-- b-tree leaves, so a range of hunk ids is one sequential read and
-- separate connections can scan separate ranges in parallel.
--
-- `emb` is `vec_quantize_int8(diff_emb, 'unit')`: each component in
-- [-1, 1] mapped linearly onto the signed 8-bit range. Rows leave with their hunk by cascade.
CREATE TABLE hunk_vector_i8 (
    hunk_id INTEGER PRIMARY KEY REFERENCES hunk(id) ON DELETE CASCADE,
    emb     BLOB NOT NULL
);

-- Backfill, so existing indexes need no re-embedding.
INSERT INTO hunk_vector_i8 (hunk_id, emb)
  SELECT v.hunk_id, vec_quantize_int8(v.diff_emb, 'unit')
  FROM vec_hunk v
  JOIN hunk h ON h.id = v.hunk_id;
