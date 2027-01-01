# Storage schema

ohara persists everything in a single SQLite file at
`$OHARA_HOME/<repo-id>/index.sqlite` (default `~/.ohara/`). A git
clone and all of its linked worktrees resolve to the same `<repo-id>`
and share that file.

![SQLite schema diagram across migrations V1 to V11 showing relational tables, vector and FTS5 tables, and worktree state](../diagrams/storage-schema.excalidraw)

The database uses:

- **WAL mode + split pools** (`crates/ohara-storage/src/codec/pool.rs`):
  a concurrent **read pool** (`pool`, deadpool default size
  `num_cpus * 4`) and a dedicated **single-connection write pool**
  (`write_pool`, `max_size(1)`). Serializing writes on one connection
  eliminates parallel-writer contention on SQLite's busy handler.
- [`sqlite-vec`](https://github.com/asg017/sqlite-vec) registered via
  `sqlite3_auto_extension` once per process so every lazily opened
  connection has `vec0` and `vec_version()`.
- **FTS5** (bundled with SQLite) for the `fts_*` virtual tables.
- **Refinery** for append-only forward migrations under
  `crates/ohara-storage/migrations/V1..V11*.sql`.

::: details Connection pragmas (applied on every pool connection via post_create)

| Pragma | Value | Why |
|--------|-------|-----|
| `busy_timeout` | `30000` (30 s) | Overrides rusqlite's 5 s default for cross-process safety |
| `journal_mode` | `WAL` | Concurrent readers alongside one writer |
| `synchronous` | `NORMAL` | Safe in WAL mode without fsync on every commit |
| `mmap_size` | `2147418112` (~2 GiB) | Memory-mapped reads for fast vector and FTS scans |
| `cache_size` | `-64000` (~64 MiB) | Per-connection page cache |
| `temp_store` | `MEMORY` | Keep sort/temp b-trees off disk |
| `foreign_keys` | `ON` | Enforce `ON DELETE CASCADE` on `hunk_symbol`, `hunk_vector_i8`, and `hunk_vector_pending` |

:::

## File permissions

The index contains your code and history, so on Linux and macOS ohara
keeps it readable by you only (`ohara_core::paths`):

- Directories ohara creates get mode `0700`, and database files
  (`index.sqlite`, `harness.sqlite` and their `-wal`/`-shm` files) get
  `0600` from the moment they exist.
- Files and directories left readable by earlier versions are tightened
  the next time ohara opens them. `tasks/` is tightened when the task log
  is opened, and each repo's directory when that repo's index is.
- `~/.ohara` itself is tightened too. If `OHARA_HOME` points at a
  directory that already exists, ohara leaves that directory's mode alone,
  since it may hold other things; what ohara stores inside it is still
  private. Run `chmod 700` on it yourself if it is ohara's alone.
- Symlinks are not followed. If a path cannot be changed (another user
  owns it, or the filesystem is read-only), ohara warns and carries on.

The daemon's socket lives in `$XDG_RUNTIME_DIR/ohara`, or otherwise in
`$TMPDIR/ohara-<uid>` (`/tmp` if `TMPDIR` is unset). ohara uses that
directory only if it is a real directory that you own, and sets it to
`0700`. Otherwise it warns and runs without the daemon.

## Tables

### V1 — initial schema

| Table | Kind | Purpose |
|-------|------|---------|
| `repo` | normal | One row per indexed repo: `id`, `path`, `first_commit_sha`, `last_indexed_commit` (legacy, unused since V7), `indexed_at`, `schema_version`. |
| `commit_record` | normal | One row per commit: `sha` (PK), `parent_sha`, `is_merge`, unix `ts`, `author`, `message`. Indexed on `ts` (`idx_commit_ts`). |
| `file_path` | normal | Interned file paths: `id` (PK), `UNIQUE(path)`, `language`, `active`. |
| `symbol` | normal | HEAD-snapshot symbols: `file_path_id`, `kind`, `name`, `qualified_name`, byte span (`span_start`, `span_end`), `blob_sha`, `source_text`. Indexed on `file_path_id`. |
| `hunk` | normal | One row per `(commit, file, hunk)`: `commit_sha`, `file_path_id`, `change_kind`, raw `diff_text`. Indexed on `(file_path_id, commit_sha)` and `commit_sha`. |
| `vec_hunk` | `vec0` | `hunk_id → diff_emb FLOAT[384]` (BGE-small). |
| `vec_commit` | `vec0` | `commit_sha → message_emb FLOAT[384]`. |
| `vec_symbol` | `vec0` | `symbol_id → source_emb FLOAT[384]`. |
| `fts_commit` | FTS5 | BM25 over commit messages (`sha UNINDEXED, message`). |
| `fts_symbol` | FTS5 | BM25 over `(qualified_name, source_text)`. |

### V2 — three-lane retrieval (v0.3)

| Table / column | Kind | Purpose |
|----------------|------|---------|
| `symbol.sibling_names` | column | JSON array of sibling-symbol names from the AST sibling-merge chunker. Defaults to `'[]'`. |
| `fts_hunk_text(hunk_id, content)` | FTS5 | BM25 lane over raw `diff_text`. |
| `fts_symbol_name(symbol_id, kind, name, sibling_names)` | FTS5 | BM25 lane over HEAD tree-sitter symbol names and siblings. |

V2 backfills both FTS tables from existing `hunk` and `symbol` rows on
first run.

### V3 — index metadata (v0.7, plan 13)

| Table / column | Kind | Purpose |
|----------------|------|---------|
| `index_metadata(repo_id, component, version, value_json, recorded_at)` | normal | Per-component record of how the index was built. Drives `CompatibilityStatus::assess` (`Compatible`, `QueryCompatibleNeedsRefresh`, `NeedsRebuild`, `Unknown`). |

Component keys recorded at the end of a successful pass: `schema`,
`embedding_model`, `embedding_dimension`, `embed_input_mode`,
`reranker_model`, `chunker_version`, `semantic_text_version`, plus
`parser_<language>` for each of the 6 supported languages.

V3 backfills only `(repo_id, 'schema', '3', …)` for pre-existing
repos; other components stay absent (`Unknown`) until an index pass
writes them.

### V4 — historical symbol attribution & semantic text (v0.7, plan 11)

| Table / column | Kind | Purpose |
|----------------|------|---------|
| `hunk.semantic_text` | column | Normalized section-structured text (commit message + hunk diff) fed to the embedder and `fts_hunk_semantic`. |
| `hunk_symbol(hunk_id, symbol_kind, symbol_name, qualified_name, attribution_kind)` | normal | Per-hunk historical symbol attribution (`ON DELETE CASCADE` on `hunk_id`). Indexed on `symbol_name`. `attribution_kind` is `exact_span` or `hunk_header`. |
| `fts_hunk_semantic(hunk_id, content)` | FTS5 | BM25 lane over `hunk.semantic_text` (feeds `Bm25SemTextLane`). |

V4 backfills `hunk.semantic_text = diff_text` and populates
`fts_hunk_semantic` so existing indexes remain searchable immediately.

### V5 — chunk embed cache (plan 27)

| Table / column | Kind | Purpose |
|----------------|------|---------|
| `chunk_embed_cache(content_hash, embed_model, diff_emb)` | `WITHOUT ROWID` | Maps `(content_hash, embed_model)` → serialized 384-dim `diff_emb` BLOB. Used by `--embed-cache semantic\|diff` so identical content is embedded once. |

### V6 — commit ULID (plan 28)

| Table / column | Kind | Purpose |
|----------------|------|---------|
| `commit_record.ulid` | column | Time-sortable deterministic ULID derived from `(commit_time, commit_sha)` so parallel-worker inserts preserve chronological order via `idx_commit_record_ulid`. |

### V7 — per-worktree indexed tips

| Table / column | Kind | Purpose |
|----------------|------|---------|
| `indexed_tip(repo_id, worktree_key, sha, updated_at)` | normal | One row per worktree: the `HEAD` its last clean pass covered. `worktree_key` is `''` for the main checkout, `.git/worktrees/<name>`'s name for linked worktrees, and `<worktree>/<sha>` for [retired tips](./indexing.md#retired-tips). PK `(repo_id, worktree_key)`. |

V7 backfills the main checkout's row (`worktree_key = ''`) from
`repo.last_indexed_commit`. From V7 on, `indexed_tip` is the sole
record of indexing progress.

### V8 — HEAD symbol snapshot provenance

| Table / column | Kind | Purpose |
|----------------|------|---------|
| `head_symbol_snapshot(repo_id, worktree_key, sha, updated_at)` | normal | One row per repo recording which worktree and commit `sha` last wrote the shared `symbol` table. Written in the same transaction as `symbol`. |

### V9 — drop unused `blob_cache`

Drops the V1 `blob_cache` table (`DROP TABLE IF EXISTS blob_cache`).
It never had a production writer; embedding deduplication is owned by
`chunk_embed_cache` (V5).

### V10 — 8-bit vectors for search

| Table / column | Kind | Purpose |
|----------------|------|---------|
| `hunk_vector_i8(hunk_id, emb)` | normal | Plain rowid table storing `vec_quantize_int8(diff_emb, 'unit')` (384 bytes/row). `ON DELETE CASCADE` on `hunk_id`. |

Because 384-byte blobs sit directly in B-tree leaves, vector search
splits the `hunk_id` range across up to **`MAX_PARALLEL_SCANS = 8`**
read connections (minimum `10,000` ids per scan), shortlists
`4 * k` candidates (`OVERSAMPLE = 4`) per range, and ranks the merged
shortlist exactly against `vec_hunk`. V10 backfills from `vec_hunk` so
no re-embedding is required.

### V11 — hunks waiting for their 8-bit vector

| Table / column | Kind | Purpose |
|----------------|------|---------|
| `hunk_vector_pending(hunk_id)` | normal | Tracks hunks missing a `hunk_vector_i8` row (`ON DELETE CASCADE` on `hunk_id`). Maintained by triggers `hunk_vector_pending_add` (AFTER INSERT ON `hunk`) and `hunk_vector_pending_done` (AFTER INSERT ON `hunk_vector_i8`). |

If a pre-V10 process kept writing during an upgrade, its new hunks
appear in `hunk_vector_pending` and the next vector search calls
`hunk_vector::fill_missing` before scanning. Current versions write
both rows in one transaction, so this table stays empty (`has_missing`
is a single `EXISTS` probe).

## Idempotency

Every write path can be retried safely without duplicating rows:

- **`put_commit`** — `INSERT OR REPLACE` on `commit_record`,
  `vec_commit`, and `fts_commit`.
- **`put_hunks`** — DELETE-then-INSERT scoped by `commit_sha` across
  `hunk`, `hunk_symbol`, `vec_hunk`, `hunk_vector_i8`,
  `fts_hunk_text`, and `fts_hunk_semantic`.
- **`put_commit_with_hunks`** — what the indexer actually calls: both
  writes in **one SQLite transaction**, so a commit row never exists
  without its hunks and 8-bit vector copy.
- **`put_head_symbols`** — replaces the entire `symbol` / `vec_symbol`
  / `fts_symbol` / `fts_symbol_name` snapshot plus
  `head_symbol_snapshot` in one transaction. Readers never see an
  empty lane mid-run.

## Indexed tips + abort safety

Each worktree's `indexed_tip` row is written once at the end of a
clean pass (any failed commit leaves it unchanged). On restart, the
walker hides every tip and skips commits that already have a
`commit_record` row. Because `put_commit_with_hunks` is atomic per
commit, an interrupted write leaves no row behind to falsely skip.

When a worktree moves to a commit that does not descend from its
prior tip (branch switch, reset, slot reuse), the old tip is kept in
`indexed_tip` under `<worktree>/<sha>` before writing the new tip.
Pruning (`PruneUnreachable`) deletes unreachable commits in batches of
500 per transaction and settles `indexed_tip` with compare-and-swap on
the SHA prune read.

## Source layout

`crates/ohara-storage/src/` is organized into:

- **`codec/`** — `pool.rs` (split read/write pools, pragmas,
  `sqlite-vec` auto-extension, SQL tracing target
  `ohara_storage::sql`), `row_codec.rs`, `vec_codec.rs`.
- **`tables/`** — one module per table or query slice (`commit`,
  `hunk`, `hunk_hit`, `hunk_symbol`, `hunk_vector`, `symbol`,
  `head_symbol_snapshot`, `repo`, `embed_cache`, `explain`,
  `index_metadata`, `indexed_tip`, `prune`).
- **`harness/`** — `SqliteTaskStore` and its separate harness schema
  migrations for `ohara task`.
- **`storage_impl.rs` / `storage_write.rs` / `tip_store.rs`** —
  implementations of the `ohara-core` storage traits.

## Why SQLite

A single static binary that survives `cp index.sqlite` and `rsync`
across machines was the core constraint. SQLite (WAL) + `sqlite-vec` +
FTS5 avoids any external database server while keeping real-world
indexes compact (~100–200 MB on QuestDB-class history).
