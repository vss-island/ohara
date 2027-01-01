# Retrieval pipeline

`find_pattern` runs a **five-lane retrieval pipeline** coordinated by
`ohara_core::retriever::coordinator::run`: query understanding →
five parallel lanes (`join_all`) → worktree visibility filter →
Reciprocal Rank Fusion → optional cross-encoder rerank (with sigmoid
normalization) → recency tie-break. Its deterministic counterpart,
`explain_change`, skips embeddings and reranking entirely and reads
straight from `git blame`.

## Architecture

![find_pattern five-lane retrieval pipeline from query parsing through visibility filter, RRF fusion, cross-encoder rerank, and recency tie-break](../diagrams/retrieval-pipeline.excalidraw)

### Query understanding & profiles

Before firing the lanes, `ohara_core::query_understanding::parse_query`
runs a deterministic, rule-based classifier (no LLM call) that
extracts `language` hints (`rust`, `python`, `java`, `kotlin`),
slash-bearing `path_terms`, quoted `symbol_terms` (backticks, single
or double quotes — handling contractions cleanly), and relative `since`
phrases (`last 30 days`, `last quarter`, …).

It maps the query to a `QueryIntent` and picks a conservative
`RetrievalProfile` surfaced in `_meta.query_profile`:

<div class="filterable" data-label="Filter query profiles">

| Intent / Profile | Trigger priority | Override vs default |
|------------------|------------------|---------------------|
| `configuration` | 1 (highest) — `where do/did we configure`, `config`, `env` | Disables `Bm25HistSym` and `Bm25HeadSym` (`symbol_lane_enabled = false`) |
| `bug_fix_precedent` | 2 — `how did/do we fix`, `regression for`, `bug`/`crash`/`error` + `fix` | `recency_multiplier = 1.5` (surfaces newer fixes first) |
| `api_usage` | 3 — `how is … called/used/invoked`, `usages of`, `callers of` | `rerank_top_k = Some(40)` (wider candidate pool for call sites) |
| `implementation_pattern` | 4 — `how did/do we`, `pattern for`, `like the existing` | Named default blend (no weight overrides) |
| `unknown` | 5 (fallthrough) | Default `RankingWeights` with all 5 lanes enabled |

</div>

> [!NOTE]
> Lane gating happens **inside** each lane via
> `RetrievalProfile::is_lane_enabled(self.id())`. Disabled lanes return
> `Ok(vec![])` without touching SQLite, keeping the coordinator
> stateless across profiles.

## Stage 1: five retrieval lanes

All five `RetrievalLane` implementations run in parallel via
`futures::future::join_all` from `crates/ohara-core/src/retriever/coordinator.rs`.
Each lane gathers up to `lane_top_k` candidates (default **`100`**,
typed as `u8`).

<div class="filterable" data-label="Filter retrieval lanes">

| Lane (`LaneId`) | Backing store | What it searches |
|-----------------|---------------|------------------|
| `Vec` | `hunk_vector_i8` → `vec_hunk` | Parallel INT8 shortlist scan (up to 8 read conns), then exact `FLOAT[384]` ranking (BGE-small-en-v1.5) |
| `Bm25Text` | `fts_hunk_text(content)` | FTS5 BM25 over raw unified `diff_text` |
| `Bm25SemText` | `fts_hunk_semantic(content)` | FTS5 BM25 over normalized `semantic_text` (commit message + hunk diff) |
| `Bm25HistSym` | `hunk_symbol` | BM25 over historical per-hunk attributed symbols (`exact_span` / `hunk_header`) |
| `Bm25HeadSym` | `fts_symbol_name(kind, name, sibling_names)` | FTS5 BM25 over HEAD-snapshot tree-sitter symbol names and merged siblings |

</div>

Every lane returns a best-first `Vec<HunkHit>`. The coordinator
deduplicates hits into a `HashMap<HunkId, Arc<HunkHit>>` so survivors
are shared by refcount — no deep clones during fusion.

## Worktree visibility filter

A git clone and its linked worktrees share one index, so the index can
hold commits that only another worktree's branch contains. Before RRF
fusion (and before the rerank pool is cut), the coordinator drops
every candidate whose commit is not the querying worktree's `HEAD` or
one of its ancestors.

On the filtered path, each lane over-fetches by
`VISIBILITY_OVERFETCH = 3` (clamped at storage's `u8` max of `255`),
then truncates back to `lane_top_k` after filtering so invisible hits
rarely starve visible slots.

- **Fast path.** The engine first tests every indexed tip (each
  worktree's, plus [retired tips](./indexing.md#retired-tips) left
  behind when a worktree moved off indexed commits) against the
  querying `HEAD`. When all of them are reachable (always true for a
  single checkout that never rewrote history), the filter is skipped
  entirely. An unborn `HEAD` returns no hits.
- **Filtered path.** Otherwise `retain_visible` collects the distinct
  `CommitSha`s across all lanes and checks them in **one batch** via
  `CommitVisibility::visible`. `"Visible"` verdicts are cached in an
  engine-wide LRU keyed by `(head, commit)` (**65,536 entries**) and
  never invalidated (ancestry is monotonic). `"Not visible"` verdicts
  are not cached because shallow or partial clones can fetch missing
  objects later.

Visibility is keyed on the `HEAD` commit SHA, never on a branch name,
so detached-`HEAD` worktrees work identically. The filter adds well
under 5 ms at p95 in `tests/perf/visibility_filter_bench.rs` (measured
with `no_rerank: true`).

## Stage 2: Reciprocal Rank Fusion

The five lane rankings are fused via `ohara_core::query::reciprocal_rank_fusion`
(Cormack et al. 2009):

$$\text{RRF}(h) = \sum_{l \in \text{lanes}} \frac{1}{k_{\text{rrf}} + \text{rank}_l(h)}$$

where $\text{rank}_l(h)$ is **1-based** within lane $l$,
absent hunks contribute $0$ from that lane, and $k_{\text{rrf}} = 60$
(`RankingWeights::rrf_k`). Ties break deterministically by
first-appearance order across the input rankings.

`ranking::fuse_to_pool` takes the top **`rerank_top_k`** candidates
(default **`20`**, tuned by the plan-23 sweep in
`tests/perf/baselines/rerank_pool_sweep.jsonl`; `40` under the
`api_usage` profile). Hits remain wrapped in `Arc` until the
rerank/recency boundary, where `Arc::try_unwrap` reclaims each
survivor in place after dropping `by_id`.

## Stage 3: cross-encoder rerank

When a reranker is attached and `no_rerank` is `false`,
`rerank::cross_encode` scores each `(query, passage)` pair with
`bge-reranker-base` (or opt-in `bge-reranker-base-int8` via
`OHARA_RERANKER=int8`). Each passage leads with the commit message:

```text
<commit_message>

<diff_text>
```

Leading with the message ensures the model's 512-token truncation only
trims the tail of long diffs — never the change's stated intent.

Raw cross-encoder logits span $(-\infty, +\infty)$, which would invert
a multiplicative recency boost for negative scores. Stage 3 therefore
applies a numerically stable logistic sigmoid before writing back to
`HunkHit::similarity`:

$$\sigma(x) = \begin{cases} \frac{1}{1 + e^{-x}} & x \ge 0 \\ \frac{e^{x}}{1 + e^{x}} & x < 0 \end{cases}$$

Opt-out: `find_pattern` accepts `no_rerank: true` (MCP) or
`--no-rerank` (CLI), skipping the model entirely and preserving the
post-RRF order with recency applied.

## Stage 4: recency tie-break

`ranking::apply_recency` applies a bounded exponential decay nudge
after the sigmoid-normalized relevance score:

$$\text{recency}(t) = e^{-\frac{\max(0, t_{\text{now}} - t)}{86400 \cdot H}}$$

$$\text{final}(h) = s(h) \cdot \left(1 + w_r \cdot \text{recency}(t_h)\right)$$

with default parameters from `RankingWeights`:

- $H = 90.0$ days (`recency_half_life_days`: $1.0$ today, $\approx 0.37$ at 90 days)
- $w_r = 0.05 \times m_{\text{profile}}$ (`recency_weight = 0.05`;
  `bug_fix_precedent` sets $m_{\text{profile}} = 1.5$)

The age subtraction saturates cleanly, zero-age hits always receive
$1.0$, and non-positive or `NaN` half-lives decay immediately to $0.0$
instead of producing `NaN`. Finally, hits truncate to `final_k`
(clamped to `1..=20`) and hydrate `related_head_symbols` in one
`get_hunk_symbols_batch` call.

::: details Default RankingWeights (crates/ohara-core/src/retriever/weights.rs)

```rust
RankingWeights {
    recency_weight: 0.05,
    recency_half_life_days: 90.0,
    rerank_top_k: 20,
    lane_top_k: 100,
    rrf_k: 60,
}
```

Both `rerank_top_k = 20` and `rrf_k = 60` are pinned by regression
unit tests in `weights.rs`.

:::

## Deterministic counterpart: `explain_change`

Unlike `find_pattern`, `explain_change` (`crates/ohara-core/src/explain/`)
uses **zero embeddings and zero reranking**, so it keeps working even
when `CompatibilityStatus` is `NeedsRebuild`.

![explain_change flow using git blame, index hydration, git CommitLookup fallback, and neighboring commits](../diagrams/explain-change-flow.excalidraw)

1. `BlameSource::blame_range` calls `git2::Repository::blame_file` at
   `HEAD` (cached per `HEAD`, file and shallow state) and maps
   working-tree line numbers onto it through a HEAD-to-workdir diff.
2. Matched commits hydrate from SQLite with full `diff_excerpt` and
   `provenance: "EXACT"` (`"INFERRED"` at a shallow boundary).
3. Commits blame finds that the index hasn't caught up with fall back
   to `CommitLookup::commit_meta` straight from git (empty
   `diff_excerpt`, noted in `_meta.explain.limitation`).
4. When `include_related` is enabled, `get_neighboring_file_commits`
   attaches up to 2 commits before + 2 after each anchor under
   `_meta.explain.related_commits` with `provenance: "INFERRED"`.

## Why this shape

Augment, Cursor, and Cody converged on the same retrieval template:
**multi-stage hybrid sparse + dense retrieve → cross-encoder rerank**,
paired with **AST-aware chunking up to a token budget**. ohara adapts
that architecture to a local-first single binary, replacing cloud
rerankers with local ONNX models and adding worktree-safe ancestry
filtering. See the
[v0.3 retrieval design spec](https://github.com/vss96/ohara/blob/main/docs/superpowers/specs/2026-05-01-ohara-v0.3-retrieval-design.md)
for the original research summary.

## Related

- [Storage schema](./storage.md) — `hunk_vector_i8`, `vec_hunk`,
  `fts_hunk_text`, `fts_hunk_semantic`, `hunk_symbol`, and
  `fts_symbol_name`.
- [Language support](./languages.md) — what populates `hunk_symbol`
  and `fts_symbol_name`.
- [`find_pattern` tool reference](../tools/find_pattern.md) and
  [`explain_change` tool reference](../tools/explain_change.md).
