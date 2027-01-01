# Quickstart

Five minutes from `curl | sh` to "Claude can ask the past how I solved
this before." Assumes the [install](./install.md) is done and both
`ohara` and `ohara-mcp` are on `PATH`.

::: steps

1. ## 1. Index a repo

   Pick a real repo with some history (more compelling with a few
   hundred commits than a fresh `git init`):

   ```sh
   cd ~/code/some-real-repo
   ohara index
   ```

   > [!TIP]
   > On Apple Silicon, pass `ohara index --embed-provider coreml` to
   > use the fixed-shape fp32 CoreML embedder (~3× CPU throughput).
   > For giant monorepos, run `ohara plan` first to inspect commit
   > share and generate `.oharaignore` suggestions.

   The first run downloads the quantized BGE-small model (~80 MB,
   one-time), walks every commit, embeds diffs, and extracts
   HEAD-snapshot symbols. The index lives at
   `$OHARA_HOME/<repo-id>/index.sqlite` (defaults to `~/.ohara/`).
   Nothing leaves your machine.

2. ## 2. Install the post-commit hook

   Keep the index fresh automatically as you commit:

   ```sh
   ohara init
   ```

   This drops a managed fenced block (`# >>> ohara managed >>>` …
   `# <<< ohara managed <<<`) into `.git/hooks/post-commit` that runs
   `ohara index --incremental` after every commit. Re-running
   `ohara init` is idempotent, preserves existing hook lines, and
   fails-closed if `ohara` isn't on `PATH` so it never blocks commits.

   Optionally append an ohara stanza to `CLAUDE.md`:

   ```sh
   ohara init --write-claude-md
   ```

   See [`ohara init`](./cli/init.md) for the full flag set.

3. ## 3. Run a query

   Sanity-check the index from the CLI before wiring into an MCP
   client:

   ::: code-group
   ```sh [find_pattern (CLI)]
   ohara query --query "retry with backoff" --k 3
   ```

   ```sh [explain_change (CLI)]
   ohara explain src/http/retry.rs --lines 1:40 --k 3
   ```

   ```sh [Fast (no rerank)]
   ohara query --query "retry with backoff" --k 3 --no-rerank
   ```
   :::

   `ohara query` prints the same JSON envelope the MCP `find_pattern`
   tool returns: commit SHA, message, file path, truncated diff
   excerpt, similarity / recency / combined scores, and
   `provenance: "INFERRED"`. The first query auto-spawns the shared
   `ohara serve` daemon to keep models warm (`--no-daemon` opts out).

4. ## 4. Wire into Claude Code

   Point Claude at `ohara-mcp` — see
   [Wiring into MCP clients](./mcp-clients.md) for the plugin and
   per-client config snippets. Both
   [`find_pattern`](./tools/find_pattern.md) and
   [`explain_change`](./tools/explain_change.md) become available in
   any session whose working directory matches an indexed repo.

:::

## What next?

::: cards
- [`find_pattern`](./tools/find_pattern.md) Semantic search over git history with five-lane fusion and cross-encoder rerank.
- [`explain_change`](./tools/explain_change.md) Deterministic `git blame` archaeology with neighboring commit context.
- [`ohara status`](./cli/status.md) Inspect freshness, worktree tips, and index compatibility verdicts.
- [Architecture overview](./architecture/overview.md) Explore the crate graph, SQLite schema, and abort-resume design.
:::
