# `explain_change`

Git-archaeology over a specific file and line range. Two questions
in one tool:

1. **"Which commits introduced these lines?"** Backed by `git blame`.
   Each blame `hits[i]` carries `provenance = "EXACT"`, except at a
   [shallow clone's boundary](#shallow-clones).
2. **"What nearby changes shaped this area?"** Plan 12 enrichment.
   Contextual commits that touched the same file around the blame
   anchors, returned under `_meta.explain.related_commits` with
   `provenance = "INFERRED"` so clients don't confuse them with
   line-level proof.

Deterministic — backed by `git blame` + a cheap indexed
`get_neighboring_file_commits` lookup, not embeddings. Companion to
[`find_pattern`](./find_pattern.md), which is semantic.

## When to use

**USE WHEN** the user:

- asks "why does this code look this way?" / "how did this get here?"
- wants "git archaeology" / "who wrote this?" / "blame this"
- wants the history of a specific block, function, or line range

**DO NOT USE** for:

- searching for similar past patterns — use
  [`find_pattern`](./find_pattern.md) instead
- inspecting current code — use Grep/Read for that
- general programming questions

## Input parameters

Schema source: `ExplainChangeInput` in
`crates/ohara-mcp/src/tools/explain_change.rs`.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `file` | string | required | Repo-relative file path (e.g. `src/auth.rs`). |
| `line_start` | integer | `1` | 1-based start line, inclusive. |
| `line_end` | integer | `0` | 1-based end line, inclusive, in the working-tree file. `0` is a sentinel meaning "end of file" — the server resolves it by reading the workdir checkout. |
| `k` | integer | `5` | Number of commits to return; clamped to `1..=20`. |
| `include_diff` | boolean | `true` | Include `diff_excerpt` in each hit. Set to `false` for a tighter response when only the blame attribution matters. |

Related commits are not an input: `ohara explain` always attaches them
and the MCP tool never does, to keep its response payload predictable.

If only `file` is provided, the tool explains the whole file (line 1
through end-of-file) with the default `k = 5`.

## Which lines are explained

Line numbers refer to the file **in the working tree**, as your editor or
`grep -n` shows it. Blame runs on the version at `HEAD`, and lines are
mapped onto it through a diff, so uncommitted insertions and deletions
above a line do not change its attribution. Checkout filters such as
`core.autocrlf` are undone first.

Lines that are not committed (staged or not) belong to no hit. They are
listed in `uncommitted_lines`, lower `blame_coverage`, and are mentioned in
`limitation`. A file that is not in `HEAD` (new, untracked or renamed and
not committed) is entirely uncommitted; a file deleted from the working
tree has no lines to explain.

Rename following across commits is whatever libgit2's blame does by
default; `ohara` adds none and does not report where history was cut by a
rename.

## Shallow clones

A shallow clone's blame credits everything older than its history to the
oldest commit it has. Hits for such a boundary commit carry
`provenance = "INFERRED"` and `limitation` says to run
`git fetch --unshallow`. A real root commit stays `EXACT`.

## Output shape

The MCP tool returns a JSON document with `hits` and `_meta` (the CLI
prints `hits` and `meta`, where `meta` is what MCP nests under
`_meta.explain`). Each hit follows the `ExplainHit` shape from
`ohara-core::explain`:

```json
{
  "hits": [
    {
      "commit_sha": "9f8e7d6c...",
      "commit_message": "Refactor auth: extract token validator",
      "commit_author": "Alex Doe",
      "commit_date": "2024-11-03T09:42:00Z",
      "blame_lines": [42, 43, 44, 45],
      "file_path": "src/auth.rs",
      "diff_excerpt": "@@ -38,6 +38,12 @@ ...",
      "diff_truncated": false,
      "provenance": "EXACT"
    }
  ],
  "_meta": {
    "index_status": { "last_indexed_commit": "9f8e7d6c...", "commits_behind_head": 0, "indexed_at": "2026-04-30T18:11:00Z" },
    "hint": null,
    "explain": {
      "lines_queried": [40, 60],
      "commits_unique": 1,
      "commits_total": 1,
      "blame_coverage": 1.0,
      "limitation": null,
      "related_commits": [
        {
          "commit_sha": "5a4b3c2d...",
          "commit_message": "auth: add token refresh helper",
          "commit_author": "Bob",
          "commit_date": "2024-10-20T14:11:00Z",
          "touched_hunks": 2,
          "provenance": "INFERRED"
        }
      ]
    }
  }
}
```

Notes on the `_meta.explain` block:

- `lines_queried` reflects the **clamped** range (the server clamps
  `line_end` to the working-tree file's length).
- `commits_unique` counts the commits in `hits`; `commits_total` counts
  the commits blame found. When `commits_total` is larger than `k`, only
  the newest `k` are returned, so the commit where lines originated may be
  missing, and `limitation` says so. Raise `k` (max 20) or narrow the
  range.
- `blame_coverage` is the fraction of queried lines that resolved to
  a commit: one the local index knows about, or one read from git by
  the fallback below. Uncommitted lines and commits that neither source
  can resolve lower it.
- `uncommitted_lines` lists uncommitted lines as inclusive
  `[first, last]` pairs, e.g. `[[1, 3], [9, 9]]`. It is omitted when
  there are none.
- `limitation` is `null`, or notes joined by `"; "` about uncommitted
  lines, a shallow boundary, commits skipped or not indexed, truncation to
  `k`, or an empty range.

### Commits not indexed yet

Blame runs against the checkout's `HEAD`, so it can name commits
the index hasn't caught up with — a commit made a moment ago, or one
on a worktree whose tip hasn't been indexed. Instead of dropping those
lines, `explain_change` reads the commit's message, author and date
straight from git and returns it as a normal `EXACT` hit with an empty
`diff_excerpt` (`diff_truncated: false`). The `limitation` field then
names them, with SHAs shortened to 7 characters:

```text
2 commit(s) not yet indexed: metadata from git, no diff excerpt (a1b2c3d, e4f5a6b)
```

Run
`ohara index` (or let the post-commit hook do it) to get diff excerpts
for them.
### Related commits

- `related_commits` (plan 12) is the file-scope context list — commits
  that touched the same file near each blame anchor. **These are NOT
  proof of line-level ownership**; they're labelled
  `provenance = "INFERRED"` and capped at 2 commits before + 2
  commits after each blame anchor, deduped across anchors. The list
  is omitted entirely when `include_related = false` or no
  neighbouring commits exist.
- `enrichment_limitation` is a free-form note when enrichment was
  constrained (e.g. "no indexed blame anchors — no contextual
  neighbours available").

### How to read the two response sections

| Field | Provenance | Meaning |
|---|---|---|
| `hits[i]` | `EXACT` | This commit introduced these specific lines (git blame). |
| `hits[i]` | `INFERRED` | Shallow boundary: the lines are at least this old. |
| `_meta.explain.related_commits[i]` | `INFERRED` | This commit touched the same file just before or after an anchor, but doesn't necessarily own these lines. Use as context, not proof. |

### Secrets and ignored files

For an [ignored file](../architecture/indexing.md#path-aware-indexing--oharaignore),
secret files included, `diff_excerpt` is empty and `limitation` says it was
withheld; commit metadata and blamed lines remain. Elsewhere, secret values
in excerpts and commit messages show as `[REDACTED]`. This is
[best effort](../architecture/indexing.md#secrets-in-history).

## Example

Invocation from an MCP client:

```json
{
  "name": "explain_change",
  "arguments": {
    "file": "src/auth.rs",
    "line_start": 40,
    "line_end": 60,
    "k": 3,
    "include_diff": true
  }
}
```

The same call from the CLI for debugging:

```sh
ohara explain src/auth.rs --lines 40:60 --k 3
```

Open-ended ranges work too: `--lines :42` (start to line 42),
`--lines 10:` (line 10 to end-of-file), no `--lines` at all (the
whole file).
