# Workspace overview

ohara is a Cargo workspace (v0.14.3, Rust edition 2021, MSRV 1.85) of
**nine library and binary crates** plus an out-of-band `tests/perf`
harness. Crate boundaries keep concrete I/O in dedicated adapters
(`ohara-storage`, `ohara-embed`, `ohara-git`, `ohara-parse`) behind
`async_trait` ports declared in `ohara-core`, while `ohara-engine`
wraps the runtime stack into a single shared Unix-socket daemon for
both the CLI and MCP server.

> [!NOTE]
> All SQL in the workspace lives exclusively in `ohara-storage`, and
> `ohara-engine` enforces `#![deny(clippy::unwrap_used, clippy::expect_used)]`
> so daemon request paths never panic on unexpected input.

## Dependency direction

![Workspace crate dependency graph showing binaries, ohara-engine, ohara-harness, adapters, and ohara-core](../diagrams/workspace-overview.excalidraw)

`ohara` (from `ohara-cli`) and `ohara-mcp` are thin binary shells.
Both compose `ohara-engine` for shared daemon execution, model
lifecycle, and LRU caching, while `ohara-cli` additionally integrates
`ohara-harness` for supervised task workflows (`ohara task`).

## Crates

::: cards
- [Storage schema](./storage.md) `ohara-storage` — SQLite (WAL), `sqlite-vec`, FTS5, refinery migrations V1–V11, and the single-writer pool.
- [Retrieval pipeline](./retrieval-pipeline.md) `ohara-core` — Five-lane `find_pattern` pipeline, query understanding, RRF, cross-encoder rerank, and `explain_change`.
- [Language support](./languages.md) `ohara-parse` — Tree-sitter 0.25 extractors for 6 languages, atomic attribution, and AST sibling-merge chunker v3.
- [Indexing & abort-resume](./indexing.md) `ohara-engine` + `ohara-core` — Parallel commit pipeline, worktree tips, retired tips, daemon writer, and compatibility verdicts.
:::

<div class="filterable" data-label="Filter crates">

| Crate | Kind | Role | Key dependencies |
|-------|------|------|------------------|
| `ohara-core` | lib | Ports, orchestration (`Indexer`, `Retriever`, `explain_change`), query understanding, ignore rules, compatibility metadata | `async-trait`, `ignore`, `ulid`, `git2` |
| `ohara-storage` | lib | SQLite backend, migrations V1–V11, single-writer pool, parallel INT8 vector scan, `SqliteTaskStore` | `rusqlite`, `sqlite-vec`, `refinery`, `deadpool-sqlite` |
| `ohara-embed` | lib | Quantized BGE-small embedder, `CoreMlFixedProvider`, CUDA opt-in, `bge-reranker-base` (and opt-in INT8) | `fastembed`, `hf-hub`, `tokenizers` |
| `ohara-git` | lib | `CommitSource`, `BlameSource`, `CommitLookup`, `CommitsBehind`, `RepoIdentity::resolve` | `git2` |
| `ohara-parse` | lib | Tree-sitter extractors (Rust, Python, Java, Kotlin, JS, TS/TSX), `TreeSitterAtomicExtractor`, chunker v3 | `tree-sitter`, 6 grammars, `git2` |
| `ohara-engine` | lib | `RetrievalEngine`, Unix-socket daemon (`ohara serve`), registry heartbeat, lazy model loading, LRU caches | `ohara-core`, `ohara-storage`, `ohara-embed`, `ohara-git`, `ohara-parse`, `blake3` |
| `ohara-harness` | lib | Outcome harness: supervisor loop, frozen contracts, guards, decision settlement, hand-back, workflows | `ohara-core`, `blake3` |
| `ohara-cli` | bin (`ohara`) | CLI commands: `init`, `index`, `plan`, `query`, `explain`, `status`, `prune`, `serve`, `daemon`, `task`, `update` | all workspace crates, `clap`, `indicatif` |
| `ohara-mcp` | bin (`ohara-mcp`) | Stdio MCP server exposing `find_pattern`, `explain_change`, and `--harness-task` `propose_decision` | `rmcp`, `ohara-engine`, adapters |
| `tests/perf` | bench | Out-of-band evals, scaling benchmarks, CoreML matrix, visibility-filter and rerank-pool sweeps | workspace crates |

</div>

### `ohara-core`

The orchestration layer (`crates/ohara-core/src/`). Declares the
`async_trait` ports (`Storage`, `StorageRead`, `StorageWrite`,
`StorageCache`, `StorageExplain`, `StorageStatus`, `EmbeddingProvider`,
`RerankProvider`, `CommitSource`, `SymbolSource`, `BlameSource`,
`CommitLookup`, `CommitsBehind`, `TipStore`, `CommitVisibility`,
`ProgressSink`) and houses:

- `retriever/` — five-lane `Retriever`, `coordinator::run`, pure RRF
  and recency math in `ranking.rs`, sigmoid cross-encode in `rerank.rs`,
  and `RankingWeights`.
- `query_understanding.rs` — deterministic rule-based `parse_query` and
  `RetrievalProfile`.
- `indexer/` — parallel `coordinator` actor pipeline, staged
  `hunk_chunk`, `attribute`, `embed`, `persist`, and `TipContext`.
- `explain/` — deterministic blame orchestrator and neighbor-commit
  enrichment.
- `index_metadata.rs` — `RuntimeIndexMetadata`, `CompatibilityStatus`,
  `EQUIVALENT_EMBEDDING_MODELS`, and `compose_hint`.
- `ignore.rs` — layered defaults + `.gitattributes` + `.oharaignore`
  filtering.

> [!TIP]
> `ohara-core` does declare `git2` in its `Cargo.toml` for core git
> types and helpers, while concrete repository walking and blaming
> stay isolated in `ohara-git`.

### `ohara-storage`

SQLite + [`sqlite-vec`](https://github.com/asg017/sqlite-vec) + FTS5
backend (`crates/ohara-storage/src/`). Owns the on-disk index format,
the append-only refinery migrations under `migrations/V1..V11*.sql`,
the split pool topology (`pool` for concurrent reads,
`write_pool` with `max_size(1)` for serialized WAL writes), and the
`SqliteTaskStore` harness backend. See [Storage schema](./storage.md).

### `ohara-embed`

Local embedding + cross-encoder reranker via
[`fastembed-rs`](https://github.com/Anush008/fastembed-rs)
(`crates/ohara-embed/src/`):

- Default embedder: **`bge-small-en-v1.5-q`** (`DEFAULT_MODEL_ID`,
  384-dim INT8 quantized ONNX, `Qdrant/bge-small-en-v1.5-onnx-Q`).
- Fixed-shape CoreML provider (`CoreMlFixedProvider`, opt-in via
  `--embed-provider coreml` on Apple Silicon) using fp32
  `bge-small-en-v1.5`, treated as vector-equivalent with `-q`.
- Optional CUDA execution provider (`--features cuda` source builds).
- Default reranker: **`bge-reranker-base`** (`DEFAULT_RERANKER_ID`),
  plus opt-in **`bge-reranker-base-int8`** via
  `OHARA_RERANKER=int8`.
- Lazy wrappers (`LazyFastEmbedProvider`, `LazyFastEmbedReranker`) so
  the daemon and `ohara-mcp` boot without blocking on model downloads.

### `ohara-git`

`git2`-backed implementations of `CommitSource`, `BlameSource`,
`CommitLookup`, `CommitsBehind`, and `RepoIdentity::resolve`.
Resolves linked worktrees via git's `commondir` so a clone and all of
its linked worktrees share a single `<repo-id>`.

### `ohara-parse`

`tree-sitter` 0.25 extractors for Rust, Python, Java, Kotlin,
JavaScript, and TypeScript/TSX (`crates/ohara-parse/src/languages/`).
Exposes both `extract_atomic_symbols` (unmerged spans for per-hunk
attribution) and `extract_for_path` (AST sibling-merge chunker v3,
500-token budget counting inter-atom gaps). See
[Language support](./languages.md).

### `ohara-engine`

Shared in-process retrieval engine and Unix-socket daemon runner
(`crates/ohara-engine/src/`). Owns:

- **`RetrievalEngine`** — shared lazy embedder, lazy reranker (with
  tiered idle unload), per-repo storage handles, and four LRU caches
  (`AncestryCache`, `BlameCache`, `EmbeddingCache`, `MetaCache`).
- **`daemon` / `server` / `ipc`** — socket listener, readiness file,
  registry heartbeat, graceful shutdown (`SHUTDOWN_GRACE = 5s`), and
  serialized per-repo index/prune jobs (`EnsureIndexed`, `IndexTip`,
  `PruneUnreachable`).

A daemon serves one version and one `OHARA_HOME`. The CLI and
`ohara-mcp` reuse it only when both match their own, and otherwise start
another, so several can run side by side. Homes are compared as real
directories (relative paths, symlinks and trailing slashes don't matter).
The registry is `daemon/<version>/registry-v2.json` under the OS cache
directory (`~/Library/Caches/ohara` on macOS, `$XDG_CACHE_HOME/ohara` or
`~/.cache/ohara` elsewhere). `ohara daemon list` and `status` show each
daemon's home; `ohara daemon stop` stops all of them.

### `ohara-harness`

Outcome harness library (`crates/ohara-harness/src/`) backing
[`ohara task`](../cli/task.md). Coordinates supervisor phases, frozen
task contracts, protected-path and test-weakening guards, decision
settlement (`decisions`), workflow starter templates (`bug`, `feature`,
`research`), and stacked-branch hand-back.

### `ohara-cli`

The `ohara` binary (`crates/ohara-cli/src/commands/`). Hosts
[`init`](../cli/init.md), [`index`](../cli/index.md), `plan`,
[`query`](../cli/query.md), [`explain`](../cli/explain.md),
[`status`](../cli/status.md), [`prune`](../cli/prune.md), `serve`,
`daemon`, [`task`](../cli/task.md), and [`update`](../cli/update.md).

### `ohara-mcp`

The `ohara-mcp` binary (`crates/ohara-mcp/src/`). Hosts `OharaService`
over stdio via [`rmcp`](https://crates.io/crates/rmcp) (`=0.1.5`)
with:

- [`find_pattern`](../tools/find_pattern.md) — semantic search over
  git history.
- [`explain_change`](../tools/explain_change.md) — blame-backed line
  provenance.
- `propose_decision` — registered **only** when launched with
  `--harness-task` (used by supervised task agents).

### `tests/perf`

Out-of-band perf harness — a workspace member but not a published
crate. Houses `context_engine_eval.rs`, `index_bench.rs`,
`visibility_filter_bench.rs`, `rerank_pool_sweep.rs`,
`coreml_matrix.rs`, and scaling benchmarks without polluting the main
crates' `[dev-dependencies]`.

## Reading order

If you're new to the codebase, follow the data flow:

1. [Indexing & abort-resume](./indexing.md) — how commits, diffs, and
   worktree tips enter the index.
2. [Storage schema](./storage.md) — how tables, vectors, FTS5 lanes,
   and migrations V1–V11 sit on disk.
3. [Retrieval pipeline](./retrieval-pipeline.md) — how `find_pattern`
   fuses five lanes and how `explain_change` resolves blame.
4. [Language support](./languages.md) — how tree-sitter extracts and
   chunks symbols across six languages.
