<p align="center"><img src="assets/logo.svg" alt="kiri — Cut through the noise." width="360"></p>

# kiri (霧)

> Cut through the noise.

An asynchronous, progressive native fuzzy finder for Windows, macOS and Linux. A shared Rust engine powers the terminal UI, noninteractive CLI and Neovim UI. See [DESIGN.md](DESIGN.md) for the architecture and planned extensions.

![kiri fuzzy file search, Japanese Migemo queries, and multi-selection](vhs/demo.gif)

## Build

```sh
cargo build --release --locked
cargo install --path crates/kiri-cli --locked
```

The executable is `kiri` (`kiri.exe` on Windows). File search and Migemo require no installed external search commands.

## Embed kiri in Rust

Use `kiri-core` for headless search or `kiri-tui` for the same interactive
picker as the CLI, without installing or spawning the `kiri` executable.
With `kiri-tui` and Tokio in your dependencies:

```rust
use kiri_tui::{Options, select, kiri_core::{CandidateInput, SessionOptions}};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let items = [
        CandidateInput::new("my-project", b"/repos/my-project".to_vec()),
        CandidateInput::new("other-project", b"/repos/other-project".to_vec()),
    ];
    let outcome = select(items, SessionOptions::default(), Options {
        prompt: Some("Repository".into()),
        ..Default::default()
    }).await?;
    if let Some(selected) = outcome.accepted {
        for item in selected {
            println!("{}", String::from_utf8_lossy(&item.value));
        }
    }
    Ok(())
}
```

The picker owns the terminal on stderr until acceptance or cancellation.
Set `Options::multi`, `initial_mode`, `preview_provider` or `theme` to customize it.
`Options::theme` takes a `kiri_tui::Theme` of ratatui `Style`s (borders, titles,
mode tags, selected row, matches, marks, status, preview); the default follows the
terminal's 16 ANSI colors and `Theme::plain()` is the monochrome look. The default
selection reverses the terminal's foreground and background. `NO_COLOR`
suppresses colors without removing text attributes such as reverse video.
Applications can offer colors in their own configuration file the way they offer
the matcher or sort order: embed `kiri_tui::ThemeConfig` (serde) in your config and
call `.theme()` (or `.theme_or(ThemePreset::CatppuccinMocha)` to choose your own
default preset) to get a `Theme`:

```toml
[theme]
preset = "nord"        # ansi | plain | catppuccin-mocha | catppuccin-latte | nord |
                       # dracula | tokyo-night | one-half-dark | solarized-dark | solarized-light
yellow = "#ffcc00"     # optional overrides: surface overlay muted blue purple green yellow red pink
```

`ansi` (the default) follows the terminal's palette. Truecolor presets use a
contrasting foreground for ordinary text on the selected row and focused preview
line. If a match color has low contrast on the selected row, the match uses a
contrasting foreground and an underline instead. Other ordinary text keeps the
terminal's foreground. Color overrides require a truecolor preset, not `ansi`
or `plain`. Unknown presets, malformed colors and misspelled keys are errors.
`kiri` itself reads this as `[ui.theme]`.
Migrating from 0.6: `Options` gained the `theme` field, so build it with
`Options { ..., ..Default::default() }` instead of listing every field.
For live candidate sources, create a `kiri_core::Session` and feed its
provider channel while running `kiri_tui::run` on a blocking thread.

## CLI

```sh
kiri files
kiri files /path/to/project
kiri pick files /path/to/project
kiri pick git_files /path/to/repo
kiri files --dirs --hidden
kiri files --query main --matcher fuzzy
kiri files --filter 'giji' --matcher migemo
kiri files --sort 'recency:desc, alphabetical:asc'
git branch | kiri
kiri --filter foo --matcher exact
```

`kiri pick NAME [ROOT]` opens a built-in or configured source, using the
current directory if no root is given. `kiri files` and `kiri grep` are aliases
for `kiri pick files` and `kiri pick grep`. `git_files` lists tracked paths in
the containing Git worktree and requires Git. `kiri pick stdin` explicitly reads
piped input and does not take a root.

`files --dirs` picks directories instead of files, excluding the search root.
`--hidden` includes hidden entries without disabling ignore rules. Directory
picks return absolute paths, do not open file previews, and can be resumed with
`kiri resume`.

Use `--read0` and `--print0` for NUL-delimited pipelines. `--filter` is noninteractive and returns all matches unless `--limit` is set; interactive output contains only confirmed selections, with `--multi` enabling marking via Tab. File outputs are absolute paths. Piped input requires a usable terminal console for interactive mode; use `--filter` in a non-console environment. Exit status 0 means a selection or matches, 1 no matches, 130 cancelled, and 2 an error.

Search modes: `fuzzy`, `exact`, `migemo`, `regex`, `fuzzy_migemo` (default), `exact_migemo`. Bare terms use the mode, `'foo` is literal substring, `^foo` prefix, `foo$` suffix, `!foo` excludes, spaces combine by AND, and standalone `|` combines by OR. Raw regex mode uses regular expressions instead of this syntax. Migemo enables queries like `giji` for `議事録`.

### Keyboard modes

The terminal finder starts in Insert mode by default. Set `[ui] initial_mode = "normal"` in the configuration to start in Normal mode, or override it for one invocation with `kiri files --initial-mode normal`. This applies to the terminal UI; Neovim uses its own `initial_mode` option.

| Key | Insert mode | Normal mode |
| --- | --- | --- |
| `Esc` | Switch to Normal | Cancel |
| `Ctrl-C` | Cancel | Cancel |
| `j` / `k` | Type characters | Navigate down / up |
| `gg` / `G` | Type characters | First / last result |
| `Ctrl-F` / `Ctrl-B` | — | Page down / up |
| `Ctrl-D` / `Ctrl-U` | — / Clear query before cursor | Half page down / up |
| `i` / `a` | Type characters | Switch to Insert |
| `q` | Type character | Cancel |
| `Ctrl-N` / `Ctrl-P`, arrows up/down | Navigate | Navigate |
| `PageDown` / `PageUp` | Page down / up | Page down / up |
| `Tab` / `Shift-Tab` | Toggle mark (with `--multi`) | Toggle mark (with `--multi`) |
| `Enter` | Accept selection | Accept selection |

### Live grep and preview

```sh
kiri grep                                  # search file contents under the current directory
kiri grep ~/src --query 'TODO' --matcher exact
kiri grep --filter 'giji'                  # Migemo: finds 議事録 from romaji
kiri grep --matcher regex --filter 'fn \w+_test'
```

Every query change cancels the running search and starts a new parallel, streaming one, so results appear while the tree is still being scanned. Hits are `<abs path>:<line>:<column>:<content>` records (`--print0` for NUL-delimited), directly usable by editors and `:cfile`. `regex` uses the query as a regular expression, `migemo` / `fuzzy_migemo` / `exact_migemo` expand it with Migemo, and `fuzzy` / `exact` search for the literal text; smart case applies. `.gitignore` rules, hidden files, binary files and files over 2 MiB are skipped (`[files]` and `[pickers.grep] max_results` in the configuration).

The `files` and `grep` pickers show a file preview next to the list (hit line centered for grep) on terminals at least 100 columns wide. `Ctrl-O` toggles it, `Shift-Up` / `Shift-Down` scroll it, and `--no-preview` disables it. Previews read only the visible window, so large files stay instant.

### Resume an interactive search

```sh
kiri files ~/src --query main
# Close the finder with Escape twice, Ctrl-C, or Enter.
kiri resume
```

`kiri resume` reopens the last interactive files or grep search, restoring
its original directory, query, search options, selected path or grep hit
(when still present), and preview preference. It searches again, so
filesystem changes are reflected. Piped input and noninteractive `--filter`
commands do not replace the saved search.

The resume state survives process restarts in the shared local history
database. Set `[history] resume = false` to stop saving or loading queries
and resume state without disabling file selection ranking.

### Updating

```sh
kiri self-update            # check, confirm, then replace the binary with the latest release
kiri self-update --yes      # no prompt (scripts)
kiri self-update --check    # only report whether a newer release exists
```

`kiri self-update` detects whether kiri was installed with `cargo install` or as a downloaded binary, and exits unchanged when it is already current. After interactive commands (never `serve`, `--filter` or `self-update`) kiri also checks for a newer release at most once every 24 hours and prints a one-line banner on stderr. Configure it in `[update]`: `mode = "off" | "notify" | "install"` (`install` downloads and swaps the binary silently; it takes effect on the next launch) and `check_interval = "24h"`. Set `KIRI_NO_AUTOUPDATE=1` to disable the check regardless of configuration.

## Neovim

The Neovim frontend lives in the separate [kiri.nvim](https://github.com/yukimemi/kiri.nvim) repository. Install the `kiri` executable on PATH and add `kiri.nvim` (not this Rust workspace) to Neovim's runtimepath.

Both frontends share the same configuration, history, and search engine.
Open a named source from Neovim with `:KiriPick NAME [root]` or
`require('kiri').source('NAME', { cwd = '/path/to/project' })`.

## Configuration

kiri uses [teravars](https://github.com/yukimemi/teravars) for shared configuration, includes, Tera templates and `[vars]`. It discovers `config.toml`, `config.*.toml`, and `config.local.toml` under `~/.config/kiri` when that directory exists, otherwise under the native config directory (`%APPDATA%/kiri` on Windows). CLI `--config PATH` and Neovim `setup({ config = PATH })` can select a specific file.

```toml
[matcher]
mode = "fuzzy_migemo"
case_sensitive = "smart"

[sorter]
order = "score:desc, frecency:desc, alphabetical:asc"
empty_query_order = "recency:desc, alphabetical:asc"

[ui]
initial_mode = "insert"

[ui.theme]
preset = "ansi"        # or a palette preset; see "Embed kiri in Rust"

[history]
enabled = true
resume = true
half_life_days = 7
max_entries = 100000

[pickers.files]
display_format = '{% raw %}{{ path | path_file_name }}{% endraw %}'

[pickers.files.sorter]
order = "recency:desc, alphabetical:asc"

[pickers.grep]
display_format = '{% raw %}{{ path | path_file_name }}:{{ line }}:{{ column }} — {{ text }}{% endraw %}'

[pickers.stdin]
display_format = '{% raw %}› {{ text }}{% endraw %}'

[pickers.items]
display_format = '{% raw %}› {{ text }}{% endraw %}'

[pickers.git_files]
display_format = '{% raw %}{{ path | path_file_name }}{% endraw %}'
```

`display_format` overrides the label for each picker. Use `[pickers.files]`, not `[files]`, which controls file discovery:

| Picker | Template variables | Default label |
| --- | --- | --- |
| `files` | `path` (relative to the search root) | Filename, then parent directory (emphasized and muted, respectively, in the terminal) |
| `grep` | `path` (relative to the search root), `line`, `column` (both 1-based; column is in bytes), `text` (shown line content) | `path:line: text` |
| `stdin` (terminal) | `text` (input record) | Input record |
| `items` (editor) | `text` (supplied item text) | Item text |
| `git_files` | `path` (relative to the Git worktree root) | Relative path |
| Configured source | `text`; `path` (absolute, only for file rows) | Original text, or the supplied path if there is no text |

To restore the original plain relative path for `files`, set `display_format = '{% raw %}{{ path }}{% endraw %}'` under `[pickers.files]`.

Templates change only presentation. Matching and sorting still use the original text; you can search for a directory even if the label shows only the file name. Selection, actions, previews, and CLI output still use the original candidate data. `--filter` does not render labels. `git_files` uses `pickers.git_files` settings, falling back to `pickers.items` for unspecified search and sort settings, not for labels.

If a label cannot be rendered, the picker uses the original label without treating the search as failed. The editor worker also falls back to original labels when longer labels would otherwise push results out of a snapshot.

Wrap expressions and control blocks that use candidate variables in `{% raw %}…{% endraw %}`. Inside that block, Tera runs when rendering a candidate rather than when loading the configuration. Outside it, configuration variables such as `vars` are available as usual:

```toml
[pickers.items]
display_format = '{% raw %}{% if text %}› {{ text }}{% else %}(empty){% endif %}{% endraw %}'
```

Prefer TOML literal strings (single quotes) to avoid an extra layer of escaping.

### Named sources

Define the input under `[sources.NAME]` and put optional search, sort, and
display settings under `[pickers.NAME]`. Built-in names (`files`, `grep`,
`git_files`, `stdin`, and the editor's `items`) cannot be redefined.

```toml
[sources.chronicle]
kind = "path_list"
file = "~/.local/state/chronicle/recent.txt"

[pickers.chronicle.sorter]
empty_query_order = "index:asc"

[sources.work_notes]
kind = "command"
argv = ["work-notes", "--format", "jsonl"]

[pickers.work_notes]
display_format = '{% raw %}{% if path is defined %}{{ text }} — {{ path | path_file_name }}{% else %}{{ text }}{% endif %}{% endraw %}'
```

Open these from the terminal with `kiri pick chronicle` or
`kiri pick work_notes /path/to/project`. The Chronicle example keeps the file's
input order when the query is empty. A path list contains one path per line.
The list filename can start with `~/`; relative list filenames and relative
entry paths resolve against the picker root.

Commands run directly (no implicit shell), with the picker root as their
working directory. Each stdout line must be a JSON object with `text`, `path`,
or both:

```jsonl
{"path":"notes/today.md"}
{"text":"Weekly review","path":"notes/weekly.md"}
{"text":"No review scheduled"}
```

A row with `path` uses the absolute file path for preview and selection, and
uses `text` for matching when supplied. A text-only row is not a file target,
even if it looks like a path; the CLI prints its original text. Custom pickers
do not replace the saved files or grep session.

On Unix, path lists preserve filename bytes even when they are not UTF-8.
In worker snapshots, `path` and `value` for such a row are MessagePack
binary values; pass those same bytes back for preview or acceptance.
UTF-8 paths and display text remain MessagePack strings.

### Styled label parts

Define named `display_parts` for any picker to style individual pieces of its
label. Each part has its own `text` template and a theme style: `accent` to
emphasize it or `muted` to make it less prominent. The terminal renders these
styles; the current Neovim frontend shows the formatted text without them.

```toml
[pickers.files]
display_format = '{% raw %}{{ parts.name }}  —  {{ parts.dir }}{% endraw %}'

[pickers.files.display_parts.name]
text = '{% raw %}{{ path | path_file_name }}{% endraw %}'
style = "accent"

[pickers.files.display_parts.dir]
text = '{% raw %}{{ path | path_parent }}{% endraw %}'
style = "muted"
```

`display_format` is required when defining `display_parts`. An override of the
`files` format does not inherit any built-in parts. The format controls
the order, repetitions, and separators; definition order does not matter.
Unused parts are not rendered. Each part's `text` uses the same candidate
variables as `display_format`, and can use Tera filters and control blocks.
In the format, insert parts directly as `{{ parts.name }}` (including inside
`if` or `for` blocks), not as filter inputs, assignments, or captured text.
Use ASCII letters, digits, and underscores for part names, starting with a
letter or underscore. Ordinary expressions or literal text alongside the
parts are unstyled, even when they produce identical text.

Match highlighting takes precedence over part colors. Styles do not insert
ANSI escapes in labels and do not affect selection values or `--filter` output.
The terminal honors `NO_COLOR` and the `plain` theme. Color-free
`display_format` templates work without any part definitions.

Available sort keys: `score`, `recency`, `frequency`, `frecency`, `alphabetical`, `path`, `length`, `depth`, `modified`, `size`, `index`, `weighted`. History is shared between CLI and Neovim using a local SQLite database. Only confirmed file choices contribute to ranking. The latest interactive file/grep search is saved separately for resume; piped or custom item text is not recorded.

## Development

For Rust callers reading subscriptions, `kiri_core::Snapshot::error` reports
search failures, and `Snapshot::warning` separately reports label-render
failures. Use `SearchMatch::display_text()` and `display_styles()` to read a
label and its styles. Code constructing a `SearchMatch` with a struct literal
can set `label_styles: None` when the label is unstyled.

```sh
cargo make check
cargo run --release -p kiri-core --example latency -- 10000
```

The latency example generates deterministic candidates and reports first result, settled discovery and query latency independently. Dictionary attribution is in [NOTICE](NOTICE).

Regenerate the demo on Linux with `bash vhs/regen.sh` (VHS 0.11.0, ttyd,
Chrome/Chromium, FFmpeg, Python 3, and Noto Sans Mono CJK JP required).
Alternatively, run the **Regenerate demo GIF** Actions workflow and download
its `demo-gif` artifact. The run summary compares the new and committed GIFs
and flags differences for visual review (recording timing can change the bytes).
If the demonstrated behavior has changed, replace `vhs/demo.gif` with the
verified `demo.gif` and submit the update in a normal pull request.
The workflow does not push changes to the repository.
