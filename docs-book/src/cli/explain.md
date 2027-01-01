# `ohara explain`

Run an `explain_change` query from the command line. Returns the same
JSON envelope as the MCP tool (see
[`explain_change`](../tools/explain_change.md)) so the result is
pipeable into `jq`.

## Usage

```
ohara explain <FILE> [PATH] [--lines START:END] [--k N] [--no-diff]
```

| Flag | Default | Description |
|------|---------|-------------|
| `FILE` (positional) | required | Repo-relative path to the file to explain. |
| `PATH` (positional) | `.` | Path to the repo. |
| `--lines` | full file | Line range as `START:END` (1-based, inclusive). Either bound may be omitted — `:42` starts at line 1, `10:` runs to end-of-file. Omit `--lines` entirely to explain the whole file. |
| `-k`, `--k` | `5` | Number of commits to return; clamped to `1..=20`. |
| `--no-diff` | off | Suppress diff excerpts in the output (only blame attribution and metadata). |

## Examples

Explain lines 40–60 of `src/auth.rs` with the top-3 contributing
commits:

```sh
ohara explain src/auth.rs --lines 40:60 --k 3
```

Explain the whole file, no diff excerpts:

```sh
ohara explain src/auth.rs --no-diff
```

Open-ended range — line 100 to end of file:

```sh
ohara explain src/auth.rs --lines 100:
```

Pipe the newest contributor SHA into another tool:

```sh
ohara explain src/auth.rs --lines 1:50 | jq -r '.hits[0].commit_sha'
```

## Notes

- Line numbers are 1-based, inclusive, and refer to the file in the
  working tree. Open-ended ranges resolve to its last line.
- Uncommitted lines are attributed to no commit and listed in
  `meta.uncommitted_lines`.
- Hits are `provenance = "EXACT"` (`git blame`, not embeddings), except at
  a shallow clone's boundary, which is `"INFERRED"`.
- `meta.commits_total` larger than `meta.commits_unique` means `--k` cut
  older commits.
- `meta.blame_coverage` is the fraction of queried lines attributed to a
  commit. `meta.limitation` says why it is below `1.0`. See
  [`explain_change`](../tools/explain_change.md) for details.
