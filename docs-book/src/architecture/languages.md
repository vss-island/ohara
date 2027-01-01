# Language support

ohara extracts symbols from source files using
[`tree-sitter`](https://tree-sitter.github.io/tree-sitter/) `0.25`.
Those symbols play two roles:

1. **Commit-time per-hunk attribution** (`extract_atomic_symbols`) —
   unmerged symbol spans intersected with each hunk's changed lines to
   populate `hunk_symbol` (`Bm25HistSymLane`).
2. **HEAD-snapshot symbol chunks** (`extract_for_path`) — sibling-merged
   chunks up to 500 tokens that populate `symbol`, `vec_symbol`,
   `fts_symbol`, and `fts_symbol_name` (`Bm25HeadSymLane`).

![Tree-sitter extraction pipeline showing 6 language modules feeding both atomic hunk attribution and the AST sibling-merge chunker](../diagrams/language-pipeline.excalidraw)

Hunks themselves (the raw diffs behind `VecLane`, `Bm25TextLane`, and
`Bm25SemTextLane`) are language-agnostic and extracted by `git2`, so
unsupported file types still appear in `find_pattern` results.

## Supported languages

<div class="filterable" data-label="Filter languages">

| Language | Extensions | Grammar crate | Parser ver. | Since | Extracted kinds (`SymbolKind`) |
|----------|------------|---------------|-------------|-------|--------------------------------|
| Rust | `.rs` | `tree-sitter-rust` 0.24 | `2` | v0.1 | `Class` (structs/enums/traits/impls), `Function`, `Method` |
| Python | `.py` | `tree-sitter-python` 0.25 | `2` | v0.1 | `Class`, `Method`, `Function` |
| Java 17+ | `.java` | `tree-sitter-java` 0.23 | `2` | v0.4 | `Class` (classes, sealed, interfaces, records, enums), `Method` (incl. constructors) |
| Kotlin 1.9/2.0 | `.kt`, `.kts` | `tree-sitter-kotlin-ng` 1.1 | `2` | v0.4 | `Class` (classes, sealed, data classes, objects, interfaces), `Function`, `Method` |
| TypeScript | `.ts`, `.tsx` | `tree-sitter-typescript` 0.23 | `1` | v0.8 | `Class` (classes, interfaces, type aliases, enums), `Function`, `Method` |
| JavaScript | `.js`, `.jsx`, `.mjs`, `.cjs` | `tree-sitter-javascript` 0.23 | `1` | v0.8 | `Class`, `Function`, `Method` |

</div>

> [!NOTE]
> Every extractor runs through `extract_atomic_symbols` in
> `crates/ohara-parse/src/lib.rs`, which unconditionally sorts atoms
> by `span_start` before handing them to the chunker. Parse errors
> swallow to an empty `Vec<Symbol>` so a single unparseable file never
> aborts an index pass.

## Java + Kotlin specifics

v0.4 targeted Spring-flavored codebases:

- **Sealed types and records** (Java 17+) and **data classes / objects /
  companion objects** (Kotlin) map to `SymbolKind::Class` so they index
  and fuse cleanly alongside ordinary classes.
- **Annotations stay inside `source_text`.** Markers like
  `@RestController`, `@Service`, `@Component`,
  `@SpringBootApplication`, `@Composable`, and `@Serializable` remain
  verbatim in `source_text`, so both embeddings and BM25 match
  framework annotations without special query syntax.

## TypeScript + JavaScript specifics

v0.8 added JS/TS extraction via `tree-sitter-typescript` 0.23 and
`tree-sitter-javascript` 0.23:

- **TypeScript** dispatches `.ts` with `TsFlavor::Ts` and `.tsx` with
  `TsFlavor::Tsx` so JSX syntax inside components never breaks parsing.
- **JavaScript** dispatches `.js`, `.jsx`, `.mjs`, and `.cjs` through
  the JS grammar.
- **Extracted idioms:** `function` declarations, `class` declarations,
  methods (including `constructor`, `get`/`set`, `static`, `async`),
  and arrow-function `const` bindings (React components/hooks), plus
  TS-only `interface`, `type` alias, and `enum` declarations.
- **Not extracted yet:** decorators (preserved inside `source_text`),
  ambient `.d.ts` `declare` blocks, and legacy TS `namespace` /
  `module` declarations.

## Chunking

All six languages share the **AST sibling-merge chunker**
(`crates/ohara-parse/src/chunker.rs`, `CHUNKER_VERSION = "3"`):

1. Receive pre-merge atoms sorted in source byte order.
2. Greedily merge consecutive atoms while the slice of `source` from
   `primary.span_start` to `last.span_end` stays within
   **`CHUNK_MAX_TOKENS = 500`** (using `CHARS_PER_TOKEN = 4`).
3. **Inter-atom gaps count against the budget** (comments, docstrings,
   whitespace, and uncaptured declarations) so merged chunks never
   silently blow past the embedder's 512-token context window.
4. Any single atom exceeding 500 tokens is emitted alone without
   subdivision.

The emitted chunk keeps the first atom's `name` as primary and stores
all merged siblings' names in source byte order in
`symbol.sibling_names` (JSON array), feeding `fts_symbol_name` so
queries match both primary symbols and neighbors that share a chunk.

::: details Per-hunk atomic attribution limit (`MAX_ATTRIBUTABLE_SOURCE_BYTES`)

During commit-time indexing, `TreeSitterAtomicExtractor` runs only on
post-image files up to **`2 MiB`** (`MAX_ATTRIBUTABLE_SOURCE_BYTES` in
`crates/ohara-core/src/indexer.rs`). Larger files (generated bundles,
minified assets, huge vendor drops) skip tree-sitter allocation and
fall back to git's hunk-header symbol name (`hunk_header`).

`symbol_line_span` translates byte offsets `(span_start, span_end)`
into 1-based inclusive line numbers to intersect against each hunk's
post-image lines.

:::

## Grammar and parser versions

Current compatibility constants exported by `ohara-parse`
(`crates/ohara-parse/src/lib.rs`):

- `CHUNKER_VERSION = "3"` — bumped from `"2"` when inter-atom gap
  bytes began counting toward the 500-token budget.
- `parser_versions()`:
  - `rust = "2"`, `python = "2"`, `java = "2"`, `kotlin = "2"`
    (modernized to `tree-sitter` 0.25 and `tree-sitter-kotlin-ng`)
  - `javascript = "1"`, `typescript = "1"`

Bumping any parser version or `CHUNKER_VERSION` triggers a
`query_compatible_needs_refresh` verdict rather than a full vector
rebuild — recover with `ohara index --force`.

## Future languages

Tracked on the [Roadmap](../roadmap.md). Adding a language requires:

1. Adding the `tree-sitter-<lang>` grammar to `Cargo.toml`.
2. Creating `crates/ohara-parse/src/languages/<lang>.rs` exposing
   `extract(path, source, blob_sha) -> Result<Vec<Symbol>>`.
3. Wiring the file extension in `extract_atomic_symbols` and adding an
   entry to `parser_versions()`.
4. Preserving annotations/decorators inside `source_text` and adding
   unit-test fixtures.
