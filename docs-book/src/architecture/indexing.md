# Indexing & abort-resume

Two processes write the SQLite index: the `ohara index` CLI, and a
running `ohara serve` daemon for incremental work (see
[Worktrees and the daemon writer](#worktrees-and-the-daemon-writer)).
This page walks through what an index pass does end-to-end, the
parallel worker pipeline, worktree tips and retired tips, compatibility
verdicts, and the abort-resume contract.

![Indexing pipeline diagram from RepoIdentity and walker task through parallel workers, atomic persist, HEAD snapshot, and abort-resume loop](../diagrams/indexing-resume.excalidraw)

## End-to-end

A full pass, in order:

1. **Resolve repo identity.** A plain clone hashes its canonical path
   + the SHA of the first commit on `HEAD`. A linked git worktree
   resolves through git's `commondir` to its main clone and takes the
   main clone's id, so a clone and all its worktrees share one
   `repo_id` (the directory name under `$OHARA_HOME/`) and one
   `index.sqlite`. The worktree itself is identified by a worktree
   key: `''` for the main checkout, the admin-dir name
   (`.git/worktrees/<name>`) for a linked one.
2. **Open / migrate the index.** `SqliteStorage::open` opens the
   concurrent read pool and single-connection `write_pool`
   (`max_size(1)`), then runs any pending refinery migrations
   (`migrations/V1..V11*.sql`).
3. **List new commits.** The walker starts at this worktree's `HEAD`
   and hides every indexed tip of every worktree (`indexed_tip`).
   Commits already present in `commit_record` are skipped too (see
   [Abort-resume contract](#abort-resume-contract)).
4. **Process commits through the worker pipeline.** Each commit runs
   `HunkChunkStage` → `AttributeStage` → `EmbedStage` →
   `PersistStage` (`put_commit_with_hunks`, one SQLite transaction per
   commit). Progress events emit every 100 commits.
5. **Extract HEAD symbols** (main checkout, or any worktree until
   main has a tip). `GitSymbolSource::open_at` parses the exact commit
   the walk started from (not a live `HEAD` that moved mid-pass) using
   tree-sitter and chunker v3. Once the main checkout has a tip,
   linked worktrees skip this step.
6. **`put_head_symbols`.** Atomically replaces `symbol` / `vec_symbol`
   / `fts_symbol` / `fts_symbol_name` and writes
   `head_symbol_snapshot` in one transaction after extraction finishes.
7. **Record the tip.** Only when every commit indexed cleanly, write
   this worktree's `indexed_tip` row to the starting `HEAD`. If the
   previous tip is not an ancestor of the new one (branch switch,
   `reset`, slot reuse), it is preserved as a
   [retired tip](#retired-tips) first.

## Chunk-level embed cache (`--embed-cache`)

`ohara index` can cache embeddings keyed by content hash so repeated
chunks cost one embed call across history:

<div class="filterable" data-label="Filter embed cache modes">

| Mode | Cache key | Embedder input | Rebuild needed when toggling? |
|------|-----------|----------------|-------------------------------|
| `off` (default) | none | `commit_msg + diff_text` | Vector-equivalent with `semantic` |
| `semantic` | `sha256(commit_msg + diff_text)` | `commit_msg + diff_text` | Vector-equivalent with `off` |
| `diff` | `sha256(diff_text)` | `diff_text` only | **Yes** (`--rebuild`) — changes vector space |

</div>

Stored in `chunk_embed_cache` (`WITHOUT ROWID`, PK
`(content_hash, embed_model)`). Commit messages remain searchable via
`fts_hunk_semantic` even in `diff` mode.

```sh
ohara index --embed-cache semantic ~/code/big-repo
ohara status ~/code/big-repo   # shows embed_cache: semantic (… KB)
```

## Path-aware indexing — `.oharaignore`

Three ignore layers merge in order, with the user layer winning so
`!negate` patterns work:

1. **Built-in defaults** (`BUILT_IN_DEFAULTS` in `ohara-core`) —
   lockfiles, `node_modules/`, `target/`, `vendor/`, `dist/`, etc., and
   [secret files](#secrets-in-history).
2. **`.gitattributes`** — paths marked `linguist-generated=true` or
   `linguist-vendored=true`.
3. **`.oharaignore`** at repo root — gitignore syntax, team-shared.

Run `ohara plan` for a fast paths-only commit-share hotmap and
suggested `.oharaignore` rules. It is **print-only by default**; pass
`--write` to update the fenced auto-generated section (or
`--write --replace` to overwrite the whole file). Commits whose changed
paths are 100% ignored are skipped without writing rows, while the tip
still advances past them.

The same rules apply to HEAD symbols and again at query time, read fresh on
every request: `find_pattern` never returns a hit from an ignored path, even
from an index built before the rule, and `explain_change` withholds its diff
excerpts (commit metadata and blamed lines remain). A rename or copy *from*
an ignored file counts as ignored.

## Secrets in history

Git history often holds credentials that were later deleted, and ohara hands
history to coding agents. Two defences apply.

**Secret files are ignored by default:** `.env`, `.env.*` and `*.env`
(except `.example` / `.sample` / `.template` files), `*.pem`, `*.key`,
`*.p12`, `*.pfx`, `*.ppk`, `*.jks`, `*.keystore`, `*.kdbx`, `id_rsa`,
`id_dsa`, `id_ecdsa`, `id_ed25519`, `.netrc`, `_netrc`, `.pgpass`,
`.htpasswd`, `.git-credentials` and `.aws/credentials`. A `!pattern` in
`.oharaignore` brings one back; its content is still redacted.

**Secret values are replaced with `[REDACTED]`** in diffs and commit
messages, before they are embedded or stored and again in every
`find_pattern` and `explain_change` response:

- private key blocks;
- AWS access key IDs, GitHub, GitLab, Slack, Stripe live, Google, OpenAI,
  Anthropic and npm tokens;
- passwords in URLs (`scheme://user:password@host`);
- literals assigned to names ending in `api_key`, `secret`, `password`,
  `token`, `private_key`, `access_key`, `credential` and the like.

Redaction is **best effort**. It favours leaving code intact, so it misses,
among others: secrets with no recognisable name or format, passphrases
containing spaces, unquoted values made only of letters or only of digits in
YAML or INI files, and the middle of a private key when a diff shows neither
its first nor its last line. It can also redact a harmless literal, such as a
test password. It is no replacement for **rotating a leaked key**.

An index built by an earlier version is filtered and redacted when queried,
but its file **still holds the original text on disk** until you rebuild it:

```sh
ohara index --rebuild --yes
```

## `--incremental` fast path

Used by the [`ohara init`](../cli/init.md) post-commit hook. Before
booting the embedder, `ohara index --incremental` counts commits
reachable from `HEAD` that no indexed tip covers. If zero, it prints
`index up-to-date at <sha>` and exits immediately without loading any
model or opening a write transaction.

When there is work, it delegates to a running daemon of the same version
and `OHARA_HOME` if reachable; otherwise it runs in-process.

## Worktrees and the daemon writer

A clone and its linked worktrees share one index (`worktree_key = ''`
for main, `.git/worktrees/<name>` for linked worktrees). When an
`ohara serve` daemon of the same version and `OHARA_HOME` is running,
`ohara index --incremental` hands the pass to it so one writer owns
the store and the warm embedder is reused.

The CLI falls back to in-process only when no daemon is registered,
it can't be reached, or it reports the repo has no index yet. Runs
with `--threads`, `--workers`, `--commit-batch`, `--embed-batch`,
`--embed-cache`, non-CPU `--embed-provider`, `--force`, or `--rebuild`
always execute in-process.

Daemon index RPC methods:

- **`EnsureIndexed { sha }`** — block until `sha` is covered by some
  indexed tip (what `ohara index --incremental` calls).
- **`IndexTip`** — queue a coalesced background pass for this worktree.
- **`PruneUnreachable`** — delete commits unreachable from any ref or
  worktree `HEAD` in batches of 500, then settle `indexed_tip` with
  compare-and-swap edits before deleting rows. Also invoked by
  [`ohara prune`](../cli/prune.md).

The main checkout is never treated as covered until it has its own
tip, so its first pass always records its tip and takes over HEAD
symbols.

### Retired tips

When a worktree moves to a commit that does not descend from its old
tip (branch switch, reset, reused slot), the old tip stays in
`indexed_tip` under `<worktree>/<sha>` (git worktree names never
contain `/`). Retired tips keep the visibility filter active whenever
the querying `HEAD` cannot reach them, preventing unmerged commits from
leaking into `main`.

They are ignored by `status`, own-tip lookups, and
`_meta.index_status`. After each successful index pass, the daemon
checks under the per-repo job lock whether any retired tip became
unreachable and prunes only then. Without a daemon, run
[`ohara prune`](../cli/prune.md).

Jobs are serialized per repository. The daemon never builds an index
from scratch and refuses to write unless the stored index is
`compatible` *and* its loaded embedder matches the stored model and
dimension.

## `--force` rebuild path

Re-extracts HEAD symbols even when `HEAD` is already indexed, swapping
the snapshot atomically in one transaction. Commit, hunk, and vector
history remain untouched. `--force` wins over `--incremental` when
both are passed. In a linked worktree, `--force` skips HEAD symbols
once the main checkout has a tip.

## Index compatibility (v0.7)

At the end of every clean pass, ohara writes per-component metadata
into `index_metadata`. On every CLI / MCP invocation,
`CompatibilityStatus::assess` (`crates/ohara-core/src/index_metadata.rs`)
compares stored rows against runtime constants:

<div class="filterable" data-label="Filter compatibility verdicts">

| Verdict | Meaning | What it gates |
|---------|---------|---------------|
| `compatible` | Every recorded component matches (note: `bge-small-en-v1.5` and `bge-small-en-v1.5-q` are treated as equivalent). | Nothing — proceed. |
| `query-compatible, refresh recommended` | A *derived* component bumped (`schema`, `chunker_version`, `semantic_text_version`, `reranker_model`, or `parser_<lang>`). | `ohara index --force` refreshes derived rows; queries keep working. |
| `needs rebuild` | A *vector-affecting* component differs (`embedding_model`, `embedding_dimension`, or `embed_input_mode`). | `ohara index --rebuild --yes` drops and rebuilds. `find_pattern` MCP refuses to run; `explain_change` still works. |
| `unknown` | Missing component rows (pre-v0.7 index or freshly migrated before any pass wrote metadata). | `ohara index --force` records current versions. |

</div>

> [!IMPORTANT]
> **Vector-affecting vs derived components:** in the current runtime
> (`SCHEMA_VERSION = "4"`), `schema` is checked as a **derived**
> component because migrations are append-only and additive. Only
> `embedding_model`, `embedding_dimension`, and `embed_input_mode`
> trigger `needs rebuild`. `EQUIVALENT_EMBEDDING_MODELS` pairs
> `bge-small-en-v1.5` (fp32 CoreML) with `bge-small-en-v1.5-q` (INT8
> CPU default) so switching providers never forces a rebuild.

Component-version constants live in their owning crates:
`ohara_parse::CHUNKER_VERSION` (`"3"`) + `parser_versions()`,
`ohara_embed::{DEFAULT_MODEL_ID, DEFAULT_DIM, DEFAULT_RERANKER_ID}`,
and `ohara_core::index_metadata::{SCHEMA_VERSION, SEMANTIC_TEXT_VERSION}`.

## Abort-resume contract

A worktree's tip advances only at the end of a completely clean pass.
Crash and Ctrl-C safety come from two invariants:

- **Per-commit skip.** The walker calls `commit_exists(sha)` (a PK
  lookup on `commit_record`) and drops already-stored commits, so
  resuming re-walks only unstored history even across merge-heavy
  graphs where `git2::Revwalk::hide(tip)` alone isn't enough.
- **One transaction per commit.** `PersistStage` writes each commit
  and all its hunks (plus `vec_hunk`, `hunk_vector_i8`, `hunk_symbol`,
  and FTS5 mirrors) via `put_commit_with_hunks` in one transaction. An
  interrupted write leaves no `commit_record` row behind, and
  DELETE-then-INSERT keeps redos duplicate-free.

## Profiling

Pass `--profile` to emit a single-line JSON `PhaseTimings` object on
stdout (`commit_walk_ms`, `diff_extract_ms`, `embed_ms`,
`storage_write_ms`, `head_symbols_ms`, and hunk-text inflation ratio
`total_diff_bytes / total_added_lines`).

## v0.6 indexer knobs

Full flag reference on [`ohara index`](../cli/index.md):

- **`--embed-provider {auto,cpu,coreml,cuda}`** — selects the ONNX
  execution provider. `coreml` runs fixed-shape fp32 BGE-small on
  Apple GPU + Neural Engine (~3× CPU throughput on Apple Silicon);
  `cuda` requires a `--features cuda` source build.
- **`--resources {auto,conservative,aggressive}`** — picks sensible
  defaults from host core count; explicit flags always override.
- **`--profile`** — emits `PhaseTimings` JSON (above).
- **Pinned progress bar** — wired via `tracing-indicatif` so log
  lines scroll cleanly above the bottom bar.

## Parallel commit pipeline (`--workers`)

`ohara index` runs a multi-worker actor pipeline by default
(`crates/ohara-core/src/indexer/coordinator/actor.rs`):

- A **walker task** filters `commit_exists(sha)` and feeds a bounded
  `tokio::sync::mpsc` channel (capacity = `n_workers`) for
  backpressure.
- **`N` worker tasks** pull commits and run `HunkChunkStage` →
  `AttributeStage` (capped at `MAX_ATTRIBUTABLE_SOURCE_BYTES = 2 MiB`)
  → `EmbedStage` → `PersistStage`.
- Writes funnel through `SqliteStorage`'s single-connection
  `write_pool` (`max_size(1)`), eliminating SQLite busy-handler drops
  while reads stay concurrent.

Each commit receives a deterministic ULID derived from
`(commit_time, commit_sha)` so order-free parallel writes preserve
chronological ordering via `ORDER BY ulid`. Default:
`--workers $(num_cpus)`; pass `--workers 1` for serial debugging.

## Known limits

::: details Operational edge cases & worktree limits

- **Running and failed passes leave untipped commits.** Commits are
  persisted as soon as they are embedded, while the tip updates only
  when the pass finishes cleanly. When every tip is visible from a
  querying `HEAD`, the visibility filter is skipped, so commits from
  an in-flight or failed sibling pass can temporarily appear.
- **Retired tips keep the filter on until pruned.** Every reset,
  amend, rebase, or branch switch leaves a retired tip. The daemon
  auto-prunes after a successful pass only when a retired tip becomes
  unreachable; CLI-only workflows need [`ohara prune`](../cli/prune.md).
- **A reachable retired tip is never pruned.** If a surviving branch
  still reaches the retired tip, the filter stays enabled for any
  `HEAD` that cannot reach it until that branch is deleted.
- **No cross-process writer lock.** The daemon serializes its own
  jobs, but concurrent CLI `--force` / `--rebuild` or in-process
  `ohara prune` can contend on SQLite (`SQLITE_BUSY`) or duplicate
  work. Data remains consistent via atomic transactions and
  compare-and-swap tip edits.
- **Unopenable worktrees are skipped when pruning.** A warning is
  logged and commits reachable only from that worktree can be pruned.
- **Index the main checkout from its root.** Running
  `ohara index src/` keys the id by that subdirectory rather than the
  main checkout root that linked worktrees resolve to.
- **An unborn main `HEAD` splits the index.** While main has no
  commits, linked worktrees derive separate ids from their own
  histories.

:::
