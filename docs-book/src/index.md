# ohara

<p align="center">
  <img src="./img/ohara-tree.webp" alt="Ohara, with the Tree of Knowledge" width="640" />
</p>

ohara is a **local-first context lineage engine** that indexes a git
repo's commits, diffs, and source symbols and serves them to AI coding
assistants through the Model Context Protocol (MCP).

Where Grep answers "where is this code?", ohara answers two
complementary questions about the *history* of the code:

- **`find_pattern`** — "how was X done before?" Ranks historical
  commits using a **five-lane retrieval pipeline** (INT8→float32 vector
  KNN + BM25 raw diff + BM25 semantic text + BM25 historical symbols +
  BM25 HEAD symbols) → worktree visibility filter → Reciprocal Rank
  Fusion → cross-encoder rerank → recency tie-break.
- **`explain_change`** — "why does THIS code look the way it does?"
  Given a file + line range, returns the commits that introduced and
  shaped those lines, ordered newest-first. Deterministic — backed by
  `git blame`, not embeddings.

![How ohara works: local repo history and tree-sitter AST feed index.sqlite, served via the shared ohara serve daemon to find_pattern and explain_change](diagrams/how-it-works.excalidraw)

## Design principles

- **Local-first.** All indexing, embedding, and retrieval happens on
  your machine with no cloud calls. One SQLite index (WAL) lives at
  `$OHARA_HOME/<repo-id>/index.sqlite` and is shared across a clone
  and all its linked worktrees.
- **Stays out of the way.** A post-commit hook installed by
  `ohara init` keeps the index fresh; `--incremental` hands work to a
  running daemon or exits in milliseconds when up to date.
- **Idempotent and abort-safe.** Each commit writes atomically in one
  SQLite transaction; killing an index mid-run resumes cleanly without
  duplicating rows or re-embedding stored commits.
- **Single static binary, one shared daemon.** Queries route to a
  local `ohara serve` daemon auto-spawned on first use and shared by
  every MCP and CLI session. Models load lazily once per machine, the
  reranker unloads when idle, and `OHARA_NO_DAEMON=1` opts out.

## Where to go next

::: cards
- [Install](./install.md) Pre-built binaries via `curl | sh`, CoreML/CUDA hardware acceleration, or build from source.
- [Quickstart](./quickstart.md) Index a repo, install the post-commit hook, and run your first query in 5 minutes.
- [Wiring into MCP clients](./mcp-clients.md) Connect Claude Code, Cursor, Codex CLI, OpenCode, or any stdio MCP client.
- [MCP tools](./tools/find_pattern.md) Full schemas and examples for `find_pattern` and `explain_change`.
- [Architecture overview](./architecture/overview.md) Crate graph, five-lane retrieval pipeline, V1–V11 SQLite schema, and abort-resume design.
- [CLI reference](./cli/index.md) Flags and behavior for `ohara index`, `init`, `query`, `explain`, `status`, `prune`, and `task`.
:::

## Status

Workspace version: **v0.14.3** (latest tagged docs highlights below;
full history in the [Changelog](./changelog.md) and plans on the
[Roadmap](./roadmap.md)).

- **Unreleased / main** — shared worktree store (`indexed_tip` V7,
  `head_symbol_snapshot` V8, `hunk_vector_i8` V10,
  `hunk_vector_pending` V11), daemon incremental indexing,
  `ohara prune`, and `ohara-harness` task supervision.
- **v0.13.0** — single-writer storage pool (`write_pool`
  `max_size(1)`), eliminating parallel-writer commit drops.
- **v0.12.0** — indexing fixes and cross-commit CoreML batch
  coalescing.
- **v0.11.0** — fixed-shape CoreML embedder (~3× Apple Silicon embed
  throughput via `--embed-provider coreml`).
- **v0.10.0** — daemon consolidation across editor sessions and lazy
  model loading with idle reranker unload.
- **v0.9.0** — quantized `bge-small-en-v1.5-q` default embedder.
- **v0.1–v0.8.x** — foundation, post-commit hook, RRF + rerank,
  Java/Kotlin/TS/JS support, `explain_change`, `ohara plan` +
  `.oharaignore`, contextual BM25 lane, chunk-embed cache, parallel
  indexer.
