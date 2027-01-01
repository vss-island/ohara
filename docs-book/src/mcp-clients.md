# Wiring into MCP clients

ohara ships as a stdio MCP server (`ohara-mcp`). Any MCP-aware client
can talk to it. The server exposes two tools — `find_pattern` and
`explain_change` — backed entirely by the local SQLite index and the
shared `ohara serve` daemon.

> [!NOTE]
> `ohara-mcp` boots without loading ONNX models. Models load lazily
> inside the shared daemon on the first `find_pattern` call, so
> starting multiple editor sessions stays instant and lightweight.

## The shape every client uses

The Model Context Protocol standardizes server registration as a
small JSON object. Most clients accept this exact shape:

```json
{
  "mcpServers": {
    "ohara": {
      "command": "/absolute/path/to/ohara-mcp",
      "args": [],
      "env": {}
    }
  }
}
```

Replace the path with `which ohara-mcp` after install. The server
reads the **current working directory of the spawning client session**
as the repo to query — open the client in an indexed repo (or any of
its linked worktrees) and ohara's tools resolve that clone's shared
index automatically.

## Client-by-client config locations

::: code-group
```json [Claude / Cursor (.mcp.json)]
{
  "mcpServers": {
    "ohara": {
      "command": "/absolute/path/to/ohara-mcp",
      "args": [],
      "env": {}
    }
  }
}
```

```toml [Codex CLI (~/.codex/config.toml)]
[mcp_servers.ohara]
command = "/absolute/path/to/ohara-mcp"
args = []
```

```json [OpenCode (opencode.json)]
{
  "mcp": {
    "ohara": {
      "type": "local",
      "command": ["/absolute/path/to/ohara-mcp"]
    }
  }
}
```
:::

### Claude Code / Claude Desktop

The recommended path is the [Claude Code plugin](./claude-code-plugin.md) —
one command installs the MCP server, registers two skills
(`ohara:lineage`, `ohara:indexing`), and auto-downloads the binary.
Manual wiring (below) is the fallback for custom setups or older
Claude Code builds without `/plugin` support.

- **Global:** `~/.claude/claude_desktop_config.json`
- **Per-repo:** `.mcp.json` or `.claude/mcp.json` in the repo root
- **CLI shortcut:** `claude mcp add ohara /absolute/path/to/ohara-mcp`
- Restart Claude after editing the config.

### Cursor

- **Global:** `~/.cursor/mcp.json`
- **Per-workspace:** `.cursor/mcp.json` in the project root
- Same JSON shape as above. Cursor discovers MCP servers on startup;
  reload the workspace after a config change.

### OpenAI Codex CLI

Codex CLI uses TOML rather than JSON. Add to `~/.codex/config.toml`:

```toml
[mcp_servers.ohara]
command = "/absolute/path/to/ohara-mcp"
args = []
```

The block name (`ohara`) is the server identifier the model sees in
tool selection — keep it short and descriptive.

### OpenCode

OpenCode reads either `~/.config/opencode/opencode.json` (global) or
an `opencode.json` in the workspace root (per-project). The MCP block
nests under an `mcp` key:

```json
{
  "mcp": {
    "ohara": {
      "type": "local",
      "command": ["/absolute/path/to/ohara-mcp"]
    }
  }
}
```

Note `command` is an array (the binary plus any args).

### Other / generic MCP clients

Any client that follows the MCP spec accepts the standard JSON shape
at the top of this page. If your client supports per-server `env`
overrides, the main env var ohara reads is `OHARA_HOME` (the index
location, defaults to `~/.ohara`). Each `OHARA_HOME` gets its own shared
daemon, so servers using different directories never see each other's
indexes.

## Per-repo wiring (recommended for teams)

When teammates have `ohara-mcp` at different paths, commit a
`.mcp.json` (or `.cursor/mcp.json`, etc.) to the repo with a relative
path or a portable command. Per-repo configs override global ones in
every client tested above.

## What every client gets

Two read-only tools against the index:

- [`find_pattern`](./tools/find_pattern.md) — semantic search over
  git history (`provenance: "INFERRED"`). Use when the user asks
  "how have we done X before?" or is about to write code with prior
  art in this repo.
- [`explain_change`](./tools/explain_change.md) — git-blame-backed
  archaeology (`provenance: "EXACT"`, plus optional `INFERRED`
  neighboring commits). Use when the user asks "why does this code
  look this way?".

The MCP server's `instructions` field guides the model on when to
reach for ohara vs. generic search.

### `_meta.compatibility` (v0.7+)

Both tools' responses include a `_meta.compatibility` object reporting
whether the opened index was built with compatible embedder / chunker
/ parser / semantic-text versions:

```json
{ "status": "compatible" }
{ "status": "query_compatible_needs_refresh", "reason": "<component> mismatch …" }
{ "status": "needs_rebuild",                "reason": "<component> mismatch …" }
{ "status": "unknown",                      "missing_components": ["…"] }
```

`_meta.hint` carries the same information as a human-readable
sentence.

> [!WARNING]
> `find_pattern` **refuses to run** when the verdict is
> `needs_rebuild` (vector-affecting mismatch on `embedding_model`,
> `embedding_dimension`, or `embed_input_mode`) and returns an
> `invalid_params` error naming `ohara index --rebuild`.
> `explain_change` continues to run under every verdict because git
> blame does not depend on embeddings.

## Bootstrapping

::: steps

1. **Index the repo.** Run `ohara index` once. Both tools degrade
   gracefully on an empty index (zero hits + `_meta.hint` explaining
   why), but you need history indexed for useful results.
2. **Keep it fresh.** Run `ohara init` to install the post-commit
   hook. Every commit then triggers `ohara index --incremental` —
   typically sub-second via the shared daemon.

:::

Both steps are described in detail in the [Quickstart](./quickstart.md).

## Verifying the wiring

In a session inside an indexed repo, ask the model:

> Use `find_pattern` to look up "retry with backoff" in this repo.

If the wiring is good, the model invokes the tool and returns JSON
hits. Common causes if it doesn't appear:

- Wrong absolute path — verify with `which ohara-mcp`.
- Binary not executable — `chmod +x` if unpacked manually.
- Client wasn't restarted / workspace wasn't reloaded after editing.
- Working directory on launch doesn't match an indexed repo.
