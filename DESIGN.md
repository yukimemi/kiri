# kiri — design

> Cut through the noise.

A native fuzzy finder for terminals, Neovim, and embedders. Windows is a first-class platform alongside Linux and macOS.

## Principles

- **Windows-first:** no shell, WSL, external search processes, or platform-specific setup in the search path. Handle native paths, Unicode, terminal input/output and process lifetime explicitly.
- **Async-first:** discovery, query compilation, matching, sorting, history, preview and persistence run off the UI thread. CPU-bound and blocking I/O work must not occupy an async executor's event-loop thread.
- **Progressive Everything:** a session is usable before discovery, matching, sorting, history loading or indexing finishes. Each update is the best result for the work processed so far; only a settled snapshot promises completeness.
- **Lazy-first:** loading the Neovim plugin performs no filesystem scan or worker launch by default. Lazy dictionary initialization, metadata on demand, reuse expensive state.
- **Composable:** providers, matchers, sorters, history, previewers, sessions and frontends have separate responsibilities. The engine does not depend on an editor, terminal or IPC.
- **Internationalization-first:** Unicode, Japanese text and Migemo are core search capabilities, not UI add-ons.
- **Configuration-driven:** one typed configuration in Rust, rendered and merged with teravars. Frontends offer per-invocation overrides rather than reimplementing configuration.
- **Zero external runtime dependencies:** use Rust libraries for search, not installed rg/fd/fzf/cmigemo commands. Bundle necessary dictionaries and SQLite.
- **Performance by design:** measure cold/warm startup, first result, input-to-render latency, cancellation, memory and throughput on all supported operating systems.

## Repositories and workspace

```text
kiri/             Rust workspace
  kiri-core       Engine, session, provider, matcher, sorter, history types, preview
  kiri-protocol   Versioned wire messages and framing
  kiri-cli        kiri executable: TUI, noninteractive CLI, stdio worker, config and history store
kiri.nvim/        Independent Lua plugin: Neovim UI, transport and editor actions
```

The repositories are released independently. Their compatibility boundary is the versioned stdio protocol; the plugin uses the installed `kiri` executable and never requires a Rust build on the Neovim startup path.

CLI and TUI use the core directly. Neovim uses one persistent worker per Neovim instance, launched lazily on first use and stopped at exit (stdin EOF is also a shutdown signal). An optional prewarm can start the same worker after startup. No global daemon or listening port is required. Lua owns the UI and editor-specific actions; it never synchronously waits for a Rust response. Only the binary location and worker prewarm policy must be bootstrap options on the Lua side, since shared TOML is interpreted by the worker.

## Engine and data model

```mermaid
flowchart LR
  P[Provider] -->|bounded input stream| M[Matcher]
  Q[Query revision] --> M
  M -->|matches| S[Sorter]
  H[History snapshot] --> S
  S -->|coalesced Top N snapshots| U[Frontend]
  U -->|accepted candidate| H
  U -->|selected candidate| V[Previewer]
```

- **Candidate:** a stable session-local ID, display text, action value, optional typed metadata. File action values are absolute paths; stdin action values preserve the exact input bytes. Never use display text as the identity, since distinct items can have the same display text.
- **Provider:** streams additions with backpressure and stops when the session closes. Initial providers are files, stdin and arbitrary items. Subsequent providers include directories, Git files, live grep, history, buffers, diagnostics, LSP symbols and help tags. Editor-specific sources can feed the arbitrary-items provider. A query-dependent provider (live grep) restarts on a new query revision; a query-independent provider (files) continues discovering, and its candidates are reused.
- **Session:** owns candidate storage, query revision, current search state, cancellation and the latest snapshot. Several isolated sessions can coexist in a worker. Query revisions increase monotonically. The frontend rejects stale revisions; selections use candidate IDs, not row numbers. Cancelled tasks cannot publish into new sessions.
- **Matcher:** compiles a query once, matches candidates in bounded batches, and returns match quality and display byte ranges. Fuzzy and Migemo can make progress independently. For a new query, re-evaluate existing candidates progressively and continue processing new arrivals.
- **Sorter:** orders all matches seen so far by configured keys; it does not decide membership. Use a bounded Top-K heap for interactive results, not the matcher's score-ranked truncated list. A changed query or ranking input triggers progressive recalculation. The final Top K must equal sorting all matching candidates then truncating. Noninteractive unlimited filtering may emit only once the full ordered result is ready.
- **Snapshot:** query revision, discovery/matching status, discovered and matched counts, visible results, diagnostic/error. Snapshots are coalesced and throttled (target at most 60 frames/s), with the first useful result published promptly. An interactive user can navigate, accept, cancel or preview before completion. Preserve explicit selection by ID across reorderings; don't accept a hidden/stale row.
- **Previewer:** asynchronously reads an excerpt for the selected candidate, keyed by selection revision. Cancel superseded previews and never read an entire large file just to display a small window.

Bounded queues limit pending work; candidate storage is separate and must be measured for large repositories. Expensive preparation, enumeration and matching are background tasks. Avoid allocations per candidate where possible; only materialize display highlights for visible results.

## Search semantics

Default matcher: `fuzzy_migemo`; available modes `fuzzy`, `exact`, `migemo`, `regex`, `fuzzy_migemo`, `exact_migemo`. Fuzzy matching uses nucleo-matcher; Migemo uses rustmigemo and its bundled compact dictionary (attribution in NOTICE). Lazy initialize the dictionary off the UI thread and reuse it. Compile each regex once per query, not per candidate. Query preparation in composite modes must not delay fuzzy results until Migemo is ready. Exact/regex/Migemo use smart case by default; support explicit case-sensitive/insensitive settings. Invalid regex is a query error, not a silent fallback.

Outside raw regex mode, fzf-style syntax: bare terms use the configured mode; `'term` is literal substring; `^term` and `term$` are literal prefix/suffix; `!term` negates; whitespace means AND, a standalone `|` separates OR alternatives; backslash escapes syntax and whitespace. Composite modes match the union per bare term. Deduplicate by candidate ID. Scores from different algorithms are not directly interchangeable: use a match-kind preference and within-kind score for the `score` sorter (Migemo before fuzzy in fuzzy_migemo, exact before Migemo in exact_migemo), and expose ranking policy separately.

For live grep, query compilation drives the text-search provider; a Migemo query becomes a regex fed into grep-searcher. Do not run an unconstrained fuzzy scan of all file contents by default.

## Sorting and history

Sort keys: `score`, `recency`, `frequency`, `frecency`, `alphabetical`, `path`, `length`, `depth`, `modified`, `size`, `index`, `weighted`. Keys support asc/desc and lexicographic chaining. Unicode lexical ordering is deterministic, with candidate ID as the final tie breaker. Missing metadata/history ranks last. `weighted` is an explicit bounded combination of within-kind normalized match strength and normalized frecency; `history_weight` only applies when that key is selected. Avoid fetching file metadata unless a requested sort key requires it.

Default nonempty query order: `score:desc, frecency:desc, alphabetical:asc`. Default empty query order: `recency:desc, alphabetical:asc`. The sorter can be overridden by picker or invocation. History data may arrive after matching starts; rerank as it becomes available.

Persist file selection history in bundled SQLite, with WAL, busy timeout, bounded retention, transactional updates and background read/write. Share across CLI and Neovim instances; use action identity (absolute path for files), not match text. Record only confirmed selections, not hover/preview. Do not persist arbitrary stdin/custom item values by default. Stats include count, most recent selection and exponentially decaying frequency, with configurable half-life in days. The same file can be found by different providers without duplicating file history.

Resume stores one last interactive file/grep search in the same database,
independently of ranking history. The state contains the source (absolute
root and discovery options), query, search overrides, selected action identity
(path and optional grep line/column), and preview preference. It never stores
result snapshots, session IDs, or arbitrary item values. Reopen by starting a
fresh session and resolve the selection as progressive results arrive.
`history.resume` controls persistence; disabling `history.enabled` disables
both ranking history and resume.

## Configuration

Use teravars, embedded defaults, discovery of `config.toml`, sorted `config.*.toml`, `config.local.toml`, and includes/vars. A config file is optional. Prefer a pre-existing `~/.config/kiri` directory for cross-platform dotfiles; otherwise use the operating system's config directory. History belongs in local state/data (or an explicitly configured path). Effective precedence: defaults < merged config < picker override < invocation override. Sort chains are scalar strings so an overriding teravars source replaces rather than appends the order.

```toml
[vars]
history_weight = 0.2

[matcher]
mode = "fuzzy_migemo"
case_sensitive = "smart"

[sorter]
order = "score:desc, frecency:desc, alphabetical:asc"
empty_query_order = "recency:desc, alphabetical:asc"
history_weight = {{ vars.history_weight }}

[history]
enabled = true
max_entries = 100000
half_life_days = 7

[pickers.files.sorter]
order = "recency:desc, alphabetical:asc"
```

## Frontends and protocol

Interactive CLI accepts piped candidates or discovers files; stdout is reserved for selected values (raw stdin bytes, optionally NUL-delimited), and the terminal renders independently of stdout. `--filter QUERY` performs noninteractive search, outputs every ordered match unless limited explicitly. Support multi-selection, query editing, actions and meaningful exit codes. The terminal UI is keyboard-driven and restores terminal state on cancel/error. Use crossterm/ratatui.

Neovim displays a floating input and list (later preview), updates asynchronously, supports multiple selections/actions, and handles buffers/paths via Neovim APIs, not shell commands. Static and streaming custom providers share the engine interface. Only editor-specific code executes editor actions.

Worker transport: stdio, MessagePack with a bounded u32 big-endian length prefix, version handshake, session IDs, query revisions, request/notification messages; no terminal output or logging on protocol stdout. Coalesce intermediate snapshots where necessary, but never lose terminal states or mix sessions. On EOF, cancel sessions and exit; reject malformed/oversize frames. IPC DTOs belong in kiri-protocol, not the engine.

Resume is an additive v2 protocol extension. The hello reply advertises
`resume: true` when enabled. A frontend sends `save_resume` with `state`
(`source`, `query`, `options`, optional `selected` and `preview`) when an
interactive file/grep picker closes. `load_resume` returns a `resume` event
with `state` (nil when empty or disabled), correlated by request ID. Save
acknowledgements follow committed writes, and requests are processed in order
off the search loop. A frontend reopens the returned source using the existing
`open` request and restores selection itself. Editor callbacks remain local.

## Implementation sequence

1. End-to-end vertical slice: workspace, teravars configuration, core progressive sessions, fuzzy/exact/regex/Migemo, configurable sort, file/items sources, stdin/filter/TUI, shared SQLite history, worker and Neovim file/items picker.
2. Done in v0.2: asynchronous bounded preview and query-dependent live grep (including Migemo; every query revision cancels and restarts a streaming parallel search). Next: file list cache and filesystem watch/delta updates; Git and directory providers.
3. Expand frontend actions, editor sources, streaming custom picker API, layouts/themes, and diagnostics. Add installation/distribution workflows and compatibility tests on Windows, Linux and macOS. Migemo is vendored as the publishable `kiri-migemo` crate (from oguna/rustmigemo, MIT).

Performance targets, not claims: <1 ms plugin-load overhead, first UI paint <16 ms, warm query response <10 ms, 60 FPS, usable streaming with 1M candidates. Record first paint and first result independently (Windows process creation contributes to the latter). Benchmark with deterministic generated inputs and real repository trees, cold/warm, and with Migemo initialization separately.
