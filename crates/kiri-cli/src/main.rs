mod config;
mod display;
mod git_files;
mod history;
mod source;
mod update;
mod worker;

use std::{
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use anyhow::{Context, Result, anyhow};
use clap::{Args as ClapArgs, Parser, Subcommand};
use config::PickerSource;
use kiri_core::{
    Candidate, CandidateInput, FilesOptions, GrepOptions, MatcherMode, ProviderEvent,
    SessionOptions, Snapshot, SortOrder,
};
use kiri_protocol::{FileOptions, ResumeState, SearchOptions, Source};
use kiri_tui::{self as tui, HistoryReceiver, InputMode, Search, value_path};
use source::BuiltinSource;
use tokio::sync::{mpsc, oneshot};

#[derive(Parser)]
#[command(name = "kiri", version, about = "A progressive fuzzy finder")]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Find matches without opening the interactive finder.
    #[arg(long, global = true, conflicts_with = "query")]
    filter: Option<String>,
    /// Initial interactive query.
    #[arg(long, global = true)]
    query: Option<String>,
    /// Start the interactive finder in Insert or Normal mode.
    #[arg(long, global = true, value_enum)]
    initial_mode: Option<InputMode>,
    /// Matcher: fuzzy, exact, migemo, regex, fuzzy_migemo, exact_migemo.
    #[arg(long, global = true)]
    matcher: Option<MatcherMode>,
    /// Sort order (e.g. score, alphabetical, frecency, modified).
    #[arg(long, global = true)]
    sort: Option<SortOrder>,
    /// Path to a configuration file.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Read NUL-delimited instead of newline-delimited stdin.
    #[arg(long, global = true)]
    read0: bool,
    /// Write NUL-delimited instead of newline-delimited records.
    #[arg(long, global = true)]
    print0: bool,
    /// Mark multiple candidates with Tab.
    #[arg(long, global = true)]
    multi: bool,
    /// Maximum number of results; filtering is unlimited by default.
    #[arg(long, global = true)]
    limit: Option<usize>,
    /// Never show the preview pane (Ctrl-O toggles it otherwise).
    #[arg(long, global = true)]
    no_preview: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Open a built-in or configured source (default root: current directory).
    Pick {
        name: String,
        root: Option<PathBuf>,
        #[command(flatten)]
        files: FileArgs,
    },
    /// Find files under a directory (default: current directory).
    Files {
        root: Option<PathBuf>,
        #[command(flatten)]
        files: FileArgs,
    },
    /// Search file contents live under a directory (default: current directory).
    ///
    /// Prints `path:line:column:text` for each selected hit.
    Grep { root: Option<PathBuf> },
    /// Resume the most recently saved interactive files or grep picker.
    Resume,
    /// Update kiri to the latest GitHub release.
    ///
    /// Detects how kiri was installed (cargo install / direct binary / dev build)
    /// and exits without changes when already up to date.
    SelfUpdate {
        /// Skip the confirmation prompt.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Report whether an update is available and exit without installing.
        #[arg(long)]
        check: bool,
    },
    /// Run the editor protocol worker.
    Serve {
        /// Communicate using stdin and stdout.
        #[arg(long)]
        stdio: bool,
    },
}

#[derive(ClapArgs)]
struct FileArgs {
    /// Find directories instead of files (files picker only).
    #[arg(long)]
    dirs: bool,
    /// Include hidden entries (files picker only).
    #[arg(long)]
    hidden: bool,
}

impl From<FileArgs> for FileOptions {
    fn from(args: FileArgs) -> Self {
        Self {
            hidden: args.hidden.then_some(true),
            directories: args.dirs,
            ..Default::default()
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    match run(args).await {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("kiri: {err:#}");
            ExitCode::from(2)
        }
    }
}

async fn run(args: Args) -> Result<u8> {
    if let Some(Command::SelfUpdate { yes, check }) = args.command {
        update::run(yes, check).await?;
        return Ok(0);
    }
    let config = config::load(args.config.as_deref())?;
    // Only interactive commands may touch the network: not the worker, not `--filter`.
    let background =
        if args.filter.is_none() && !matches!(args.command, Some(Command::Serve { .. })) {
            update::spawn(&config.update)
        } else {
            None
        };
    let code = run_command(args, config).await?;
    if let Some(background) = background {
        update::finish(background).await;
    }
    Ok(code)
}

async fn run_command(mut args: Args, config: config::Config) -> Result<u8> {
    let mut resume = None;
    let (picker, root, file_overrides) = match args.command.take() {
        Some(Command::SelfUpdate { .. }) => {
            unreachable!("handled before loading the configuration")
        }
        Some(Command::Serve { stdio }) => {
            anyhow::ensure!(stdio, "serve requires --stdio");
            worker::run(config).await?;
            return Ok(0);
        }
        Some(Command::Pick { name, root, files }) => (name, root, files.into()),
        Some(Command::Grep { root }) => ("grep".into(), root, FileOptions::default()),
        Some(Command::Files { root, files }) => ("files".into(), root, files.into()),
        Some(Command::Resume) => {
            let state = history::load_resume(&config.history)
                .await?
                .context("no saved picker to resume")?;
            let (picker, root, options) = match &state.source {
                Source::Files { root, options } => ("files", root, options),
                Source::Grep { root, options } => ("grep", root, options),
                Source::Items { .. } => anyhow::bail!("cannot resume an items picker"),
                Source::GitFiles { .. } => anyhow::bail!("cannot resume a Git files picker"),
                Source::Named { .. } => anyhow::bail!("cannot resume a named source"),
            };
            let input = (picker.into(), Some(PathBuf::from(root)), options.clone());
            resume = Some(state);
            input
        }
        None if io::stdin().is_terminal() => ("files".into(), None, FileOptions::default()),
        None => ("stdin".into(), None, FileOptions::default()),
    };
    let source = config.source(&picker)?;
    let files = matches!(source, PickerSource::Builtin(BuiltinSource::Files));
    let grep = matches!(source, PickerSource::Builtin(BuiltinSource::Grep));
    let stdin = matches!(source, PickerSource::Builtin(BuiltinSource::Stdin));
    let custom = matches!(source, PickerSource::Configured(_));
    anyhow::ensure!(
        resume.is_some()
            || files
            || (!file_overrides.directories && file_overrides.hidden.is_none()),
        "--dirs and --hidden are only supported by the files picker"
    );
    let root = if stdin {
        anyhow::ensure!(root.is_none(), "the stdin picker does not take a root");
        None
    } else {
        Some(
            root.map_or_else(std::env::current_dir, std::path::absolute)
                .context("resolving the search root")?,
        )
    };
    let filtering = args.filter.is_some();
    let query_override = args.filter.take().or(args.query.take());
    let (query, saved_options, selected, preview) = match resume {
        Some(state) => {
            let selected = if query_override.as_ref().is_none_or(|q| q == &state.query) {
                state.selected
            } else {
                None
            };
            (
                query_override.unwrap_or(state.query),
                state.options,
                selected,
                state.preview,
            )
        }
        None => (
            query_override.unwrap_or_default(),
            SearchOptions::default(),
            None,
            None,
        ),
    };
    let options = resolve_options(&config, &picker, query, &args, saved_options, filtering);
    let mut files_options = config.files_options();
    if let Some(hidden) = file_overrides.hidden {
        files_options.hidden = hidden;
    }
    if let Some(respect_ignore) = file_overrides.respect_ignore {
        files_options.respect_ignore = respect_ignore;
    }
    if files {
        files_options.directories = file_overrides.directories;
        files_options.metadata |=
            options.sort.needs_metadata() || options.empty_query_sort.needs_metadata();
    }
    let save = if !filtering && (files || grep) && config.history.resume_enabled() {
        root.as_ref()
            .and_then(|root| new_resume(&picker, root, &options, &files_options))
    } else {
        None
    };
    let history = if files && config.history.enabled {
        let (tx, rx) = oneshot::channel();
        let history_config = config.history.clone();
        tokio::spawn(async move {
            let _ = tx.send(history::load(&history_config).await);
        });
        Some(rx)
    } else {
        None
    };
    let ui = tui::Options {
        multi: args.multi,
        previewable: !stdin && !files_options.directories && !args.no_preview,
        preview_file_targets_only: custom,
        preview,
        selected,
        initial_mode: args.initial_mode.unwrap_or(config.ui.initial_mode),
        // `--filter` never draws a UI, so a bad `[ui.theme]` must not break it.
        theme: if filtering {
            Default::default()
        } else {
            config
                .ui
                .theme
                .theme()
                .context("invalid [ui.theme] configuration")?
        },
        ..Default::default()
    };
    let (result, grep_root) = if grep {
        let session = config.start_grep(
            GrepOptions {
                root: root.as_ref().expect("grep root").clone(),
                query: options.query,
                matcher: options.matcher,
                case_sensitive: options.case_sensitive,
                files: files_options,
                limit: options.limit.unwrap_or(usize::MAX),
                ..Default::default()
            },
            !filtering,
        );
        (search_outcome(session, history, filtering, ui).await?, root)
    } else {
        let session = match source {
            PickerSource::Builtin(BuiltinSource::Files) => config.start_files(
                root.expect("files root"),
                files_options,
                options,
                !filtering,
            ),
            PickerSource::Builtin(BuiltinSource::GitFiles) => {
                config.start_git_files(root.expect("Git files root"), options, !filtering)
            }
            PickerSource::Configured(source) => config.start_configured(
                &picker,
                source,
                root.expect("configured source root"),
                options,
                !filtering,
            ),
            PickerSource::Builtin(BuiltinSource::Stdin) => {
                let (session, input) =
                    config.start_candidates((!filtering).then_some("stdin"), options);
                // A blocking read can outlive the session, especially with a named pipe.
                // A dedicated thread must not keep Tokio runtime shutdown waiting.
                let read0 = args.read0;
                std::thread::Builder::new()
                    .name("kiri-stdin".into())
                    .spawn(move || read_stdin(io::stdin().lock(), read0, input))
                    .context("starting stdin reader")?;
                session
            }
            PickerSource::Builtin(BuiltinSource::Grep) => unreachable!("grep handled above"),
        };
        (search_outcome(session, history, filtering, ui).await?, None)
    };
    let grep_root = grep_root.as_deref();
    match result {
        SearchOutcome::Filtered(snapshot) => {
            if snapshot.results.is_empty() {
                return Ok(1);
            }
            print_candidates(
                snapshot.results.iter().map(|item| &*item.candidate),
                grep_root,
                args.print0,
            )?;
            Ok(0)
        }
        SearchOutcome::Interactive(outcome) => {
            if let Some(values) = &outcome.accepted {
                print_candidates(values.iter().map(|item| &**item), grep_root, args.print0)?;
            }
            if let Some(mut state) = save
                && outcome.savable
            {
                state.query = outcome.query;
                state.selected = outcome.selected;
                state.preview = outcome.preview;
                if let Err(err) = history::save_resume(&config.history, state).await {
                    eprintln!("kiri: saving resume state: {err:#}");
                }
            }
            if let Some(values) = outcome.accepted {
                if files && config.history.enabled {
                    history::record(
                        &config.history,
                        values.into_iter().map(|item| item.value.clone()).collect(),
                    )
                    .await?;
                }
                Ok(0)
            } else {
                Ok(130)
            }
        }
    }
}

fn resolve_options(
    config: &config::Config,
    picker: &str,
    query: String,
    args: &Args,
    saved: SearchOptions,
    filtering: bool,
) -> SessionOptions {
    let limit = args.limit.or(saved.limit);
    let mut options = config.session_options(picker, query, limit);
    if filtering {
        // Configuration limits bound interactive rendering, not batch output.
        // A saved or explicitly requested limit still applies when resuming.
        options.limit = limit;
    }
    if let Some(matcher) = args.matcher.or(saved.matcher) {
        options.matcher = matcher;
    }
    if let Some(case_sensitive) = saved.case_sensitive {
        options.case_sensitive = case_sensitive;
    }
    if let Some(sort) = saved.sort {
        options.empty_query_sort = sort.clone();
        options.sort = sort;
    }
    if let Some(sort) = saved.empty_query_sort {
        options.empty_query_sort = sort;
    }
    if let Some(sort) = &args.sort {
        options.empty_query_sort = sort.clone();
        options.sort = sort.clone();
    }
    if let Some(weight) = saved.history_weight {
        options.history_weight = weight;
    }
    options
}

fn new_resume(
    picker: &str,
    root: &Path,
    options: &SessionOptions,
    files: &FilesOptions,
) -> Option<ResumeState> {
    let root = root.to_str()?.to_owned();
    // A zero CLI limit has historically been allowed, but cannot be persisted.
    if options.limit == Some(0) {
        return None;
    }
    let file_options = FileOptions {
        hidden: Some(files.hidden),
        respect_ignore: Some(files.respect_ignore),
        directories: files.directories,
    };
    Some(ResumeState {
        source: if picker == "grep" {
            Source::Grep {
                root,
                options: file_options,
            }
        } else {
            Source::Files {
                root,
                options: file_options,
            }
        },
        query: String::new(),
        options: SearchOptions {
            matcher: Some(options.matcher),
            case_sensitive: Some(options.case_sensitive),
            sort: Some(options.sort.clone()),
            empty_query_sort: Some(options.empty_query_sort.clone()),
            history_weight: Some(options.history_weight),
            limit: options.limit,
        },
        selected: None,
        preview: None,
    })
}

enum SearchOutcome {
    Filtered(Arc<Snapshot>),
    Interactive(tui::Outcome),
}

async fn search_outcome(
    session: impl Search,
    history: Option<HistoryReceiver>,
    filtering: bool,
    ui: tui::Options,
) -> Result<SearchOutcome> {
    if filtering {
        Ok(SearchOutcome::Filtered(filter(&session, history).await?))
    } else {
        Ok(SearchOutcome::Interactive(tui::run(&session, history, ui)?))
    }
}

fn print_candidates<'a>(
    candidates: impl Iterator<Item = &'a Candidate>,
    grep_root: Option<&Path>,
    print0: bool,
) -> io::Result<()> {
    if let Some(root) = grep_root {
        write_values(
            io::stdout().lock(),
            candidates.filter_map(|hit| grep_record(root, hit)),
            print0,
        )
    } else {
        write_values(
            io::stdout().lock(),
            candidates.map(|item| &item.value),
            print0,
        )
    }
}

/// `<absolute path>:<line>:<column>:<content>`, where content is the hit text after
/// the `<relative path>:<line>: ` prefix in the original grep candidate text.
fn grep_record(root: &Path, hit: &Candidate) -> Option<Vec<u8>> {
    let location = hit.location?;
    let path = value_path(&hit.value);
    let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy();
    let prefix = relative.len() + format!(":{}: ", location.line).len();
    let content = hit.text.get(prefix..).unwrap_or_default();
    let mut record = hit.value.clone();
    record
        .extend_from_slice(format!(":{}:{}:{content}", location.line, location.column).as_bytes());
    Some(record)
}

async fn filter(search: &impl Search, history: Option<HistoryReceiver>) -> Result<Arc<Snapshot>> {
    let mut snapshots = search.subscribe();
    let history_revision = if let Some(history) = history {
        search.set_history(history.await.context("loading history")??)
    } else {
        0
    };
    loop {
        {
            let snapshot = snapshots.borrow_and_update();
            if !snapshot.discovering
                && !snapshot.matching
                && snapshot.history_revision >= history_revision
            {
                if let Some(error) = &snapshot.error {
                    return Err(anyhow!("{error}"));
                }
                return Ok(snapshot.clone());
            }
        }
        snapshots
            .changed()
            .await
            .context("search ended before completion")?;
    }
}

fn read_stdin(mut reader: impl BufRead, read0: bool, input: mpsc::Sender<ProviderEvent>) {
    let delimiter = if read0 { 0 } else { b'\n' };
    while !input.is_closed() {
        let mut value = Vec::new();
        match reader.read_until(delimiter, &mut value) {
            Ok(0) => break,
            Ok(_) => {
                if value.last() == Some(&delimiter) {
                    value.pop();
                    if !read0 && value.last() == Some(&b'\r') {
                        value.pop();
                    }
                }
                let text = String::from_utf8_lossy(&value).into_owned();
                if input
                    .blocking_send(ProviderEvent::Candidate(CandidateInput::new(text, value)))
                    .is_err()
                {
                    break;
                }
            }
            Err(err) => {
                let _ = input.blocking_send(ProviderEvent::Error(format!("reading stdin: {err}")));
                break;
            }
        }
    }
}

fn write_values<V: AsRef<[u8]>>(
    mut writer: impl Write,
    values: impl IntoIterator<Item = V>,
    print0: bool,
) -> io::Result<()> {
    let delimiter = if print0 { b'\0' } else { b'\n' };
    for value in values {
        writer.write_all(value.as_ref())?;
        writer.write_all(&[delimiter])?;
    }
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_explicit_cli_overrides_to_saved_search_options() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("kiri.toml");
        std::fs::write(&path, "[sorter]\nhistory_weight = 0.4\n")?;
        let config = config::load(Some(&path))?;
        let args = Args::try_parse_from(["kiri", "resume", "--filter", "new"])?;
        let saved = SearchOptions {
            matcher: Some(MatcherMode::Exact),
            case_sensitive: Some(kiri_core::CaseSensitivity::Respect),
            sort: Some("alphabetical".parse().unwrap()),
            empty_query_sort: Some("modified".parse().unwrap()),
            history_weight: Some(0.7),
            limit: Some(12),
        };
        let restored = resolve_options(&config, "files", "new".into(), &args, saved.clone(), true);
        assert_eq!(restored.matcher, MatcherMode::Exact);
        assert_eq!(restored.case_sensitive, kiri_core::CaseSensitivity::Respect);
        assert_eq!(restored.sort, "alphabetical".parse().unwrap());
        assert_eq!(restored.empty_query_sort, "modified".parse().unwrap());
        assert_eq!(restored.history_weight, 0.7);
        assert_eq!(restored.limit, Some(12));

        let args = Args::try_parse_from([
            "kiri",
            "resume",
            "--filter",
            "new",
            "--matcher",
            "regex",
            "--sort",
            "score",
            "--limit",
            "3",
        ])?;
        let restored = resolve_options(&config, "files", "new".into(), &args, saved, true);
        assert_eq!(restored.matcher, MatcherMode::Regex);
        assert_eq!(restored.case_sensitive, kiri_core::CaseSensitivity::Respect);
        assert_eq!(restored.sort, "score".parse().unwrap());
        assert_eq!(restored.empty_query_sort, "score".parse().unwrap());
        assert_eq!(restored.history_weight, 0.7);
        assert_eq!(restored.limit, Some(3));

        let args = Args::try_parse_from(["kiri", "resume", "--filter", "new"])?;
        let restored = resolve_options(
            &config,
            "files",
            "new".into(),
            &args,
            SearchOptions::default(),
            true,
        );
        assert_eq!(restored.limit, None);
        Ok(())
    }

    fn read_records(bytes: &[u8], read0: bool) -> Vec<CandidateInput> {
        let (tx, mut rx) = mpsc::channel(10);
        read_stdin(bytes, read0, tx);
        let mut result = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                ProviderEvent::Candidate(candidate) => result.push(candidate),
                ProviderEvent::Error(err) => panic!("unexpected error: {err}"),
            }
        }
        result
    }

    #[test]
    fn preserves_binary_values_and_empty_records() {
        let candidates = read_records(b"a\n\xff\0\0b\0", true);
        assert_eq!(
            candidates
                .iter()
                .map(|c| c.value.as_slice())
                .collect::<Vec<_>>(),
            [b"a\n\xff".as_slice(), b"", b"b"]
        );
        assert_eq!(candidates[0].text, "a\n\u{fffd}");
        let mut output = Vec::new();
        let values = candidates.into_iter().map(|c| c.value).collect::<Vec<_>>();
        write_values(&mut output, &values, true).unwrap();
        assert_eq!(output, b"a\n\xff\0\0b\0");
    }

    #[test]
    fn strips_line_endings_but_not_unterminated_carriage_return() {
        let candidates = read_records(b"a\r\n\nlast\r", false);
        assert_eq!(
            candidates
                .iter()
                .map(|c| c.value.as_slice())
                .collect::<Vec<_>>(),
            [b"a".as_slice(), b"", b"last\r"]
        );
    }

    #[test]
    fn grep_records_use_absolute_paths_and_keep_the_hit_text_verbatim() {
        let root = PathBuf::from(if cfg!(windows) {
            r"C:\Users\名前\proj"
        } else {
            "/home/名前/proj"
        });
        let relative = Path::new("src").join("日本語: 5: x.rs");
        let path = root.join(&relative);
        let content = "fn 関数() { // 7: ok:";
        let hit = Candidate {
            id: 0,
            text: format!("{}:{}: {content}", relative.to_string_lossy(), 42),
            value: path.as_os_str().as_encoded_bytes().to_vec(),
            file_target: false,
            size: None,
            modified: None,
            location: Some(kiri_core::Location {
                line: 42,
                column: 4,
            }),
        };
        let mut expected = path.to_string_lossy().into_owned();
        expected.push_str(&format!(":42:4:{content}"));
        assert_eq!(grep_record(&root, &hit).unwrap(), expected.as_bytes());
        let mut output = Vec::new();
        write_values(&mut output, grep_record(&root, &hit), true).unwrap();
        assert_eq!(output, [expected.as_bytes(), b"\0"].concat());
        assert_eq!(value_path(&hit.value), path);
    }
}
