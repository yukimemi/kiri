//! Live grep: the query drives the provider. Every query revision cancels the
//! running search and starts a new parallel directory walk whose hits stream
//! into progressive snapshots (the same `Snapshot` frontends already render).

use crate::{
    Candidate, CaseSensitivity, FilesOptions, Location, MatchKind, MatcherMode, SearchMatch,
    Snapshot, StyledLabel,
    display::{DisplayLabel, LabelOverlap},
    matcher::migemo_pattern,
};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder, sinks::Lossy};
use ignore::{WalkBuilder, WalkState};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const MAX_TEXT_BYTES: usize = 300;

#[derive(Debug, Clone)]
pub struct GrepOptions {
    pub root: PathBuf,
    pub query: String,
    /// `regex` uses the query verbatim, `migemo*` expands it with Migemo, anything
    /// else is a literal substring search.
    pub matcher: MatcherMode,
    pub case_sensitive: CaseSensitivity,
    pub files: FilesOptions,
    /// Search stops after this many matching lines.
    pub limit: usize,
    /// Larger files are skipped.
    pub max_file_size: u64,
}

impl Default for GrepOptions {
    fn default() -> Self {
        Self {
            root: PathBuf::from("."),
            query: String::new(),
            matcher: MatcherMode::default(),
            case_sensitive: CaseSensitivity::default(),
            files: FilesOptions::default(),
            limit: 1000,
            max_file_size: 2 * 1024 * 1024,
        }
    }
}

#[derive(Clone)]
struct Query {
    revision: u64,
    text: String,
}

type DisplayFormat = dyn Fn(&str, Location, &str) -> Result<StyledLabel, String> + Send + Sync;

pub struct GrepSession {
    query: watch::Sender<Query>,
    snapshots: watch::Receiver<Arc<Snapshot>>,
    cancel: CancellationToken,
}

impl GrepSession {
    /// Must be called inside a Tokio runtime. Dropping the session cancels the search.
    pub fn start(options: GrepOptions) -> Self {
        Self::start_inner(options, None)
    }

    /// Format labels from the relative path, hit location and shown line content.
    /// On failure, use the original label and report a warning in the snapshot.
    pub fn start_with_display(
        options: GrepOptions,
        format: impl Fn(&str, Location, &str) -> Result<String, String> + Send + Sync + 'static,
    ) -> Self {
        Self::start_with_styled_display(options, move |path, location, text| {
            format(path, location, text).map(StyledLabel::plain)
        })
    }

    /// Like [`Self::start_with_display`], with styles on the displayed text.
    /// Empty, invalid UTF-8 and overlapping spans are discarded.
    pub fn start_with_styled_display(
        options: GrepOptions,
        format: impl Fn(&str, Location, &str) -> Result<StyledLabel, String> + Send + Sync + 'static,
    ) -> Self {
        Self::start_inner(options, Some(Arc::new(format)))
    }

    fn start_inner(options: GrepOptions, format: Option<Arc<DisplayFormat>>) -> Self {
        let initial = Query {
            revision: 0,
            text: options.query.clone(),
        };
        let (query, query_rx) = watch::channel(initial);
        let (snapshot_tx, snapshots) = watch::channel(Arc::new(empty(0, &options.query, true)));
        let cancel = CancellationToken::new();
        tokio::spawn(run(options, query_rx, snapshot_tx, cancel.clone(), format));
        Self {
            query,
            snapshots,
            cancel,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.snapshots.clone()
    }

    pub fn set_query(&self, query: impl Into<String>) -> u64 {
        let mut revision = 0;
        let text = query.into();
        self.query.send_modify(|state| {
            state.revision += 1;
            revision = state.revision;
            state.text = text;
        });
        revision
    }
}

impl Drop for GrepSession {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn empty(revision: u64, query: &str, searching: bool) -> Snapshot {
    Snapshot {
        revision,
        history_revision: 0,
        query: query.to_string(),
        discovering: searching,
        matching: false,
        candidates: 0,
        matched: 0,
        results: Vec::new(),
        error: None,
        warning: None,
    }
}

async fn run(
    options: GrepOptions,
    mut query: watch::Receiver<Query>,
    snapshots: watch::Sender<Arc<Snapshot>>,
    cancel: CancellationToken,
    format: Option<Arc<DisplayFormat>>,
) {
    let mut job: Option<CancellationToken> = None;
    loop {
        let current = query.borrow_and_update().clone();
        if let Some(previous) = job.take() {
            previous.cancel();
        }
        let token = cancel.child_token();
        job = Some(token.clone());
        tokio::spawn(search(
            options.clone(),
            current,
            snapshots.clone(),
            token,
            format.clone(),
        ));
        tokio::select! {
            _ = cancel.cancelled() => break,
            changed = query.changed() => if changed.is_err() { break },
        }
    }
    if let Some(job) = job {
        job.cancel();
    }
}

struct Hit {
    path: PathBuf,
    relative: String,
    line: u64,
    column: usize,
    content: String,
    /// Byte ranges in `content`.
    ranges: Vec<(usize, usize)>,
}

struct Collected {
    result: SearchMatch,
    key: (String, u64),
}

async fn search(
    options: GrepOptions,
    query: Query,
    snapshots: watch::Sender<Arc<Snapshot>>,
    job: CancellationToken,
    format: Option<Arc<DisplayFormat>>,
) {
    let publish = |snapshot: Snapshot| {
        if !job.is_cancelled() {
            snapshots.send_replace(Arc::new(snapshot));
        }
    };
    if query.text.is_empty() {
        publish(empty(query.revision, "", false));
        return;
    }
    publish(empty(query.revision, &query.text, true));
    let stop = job.child_token();
    let (hit_tx, mut hit_rx) = mpsc::channel(256);
    let walker = {
        let (options, text, stop) = (options.clone(), query.text.clone(), stop.clone());
        tokio::task::spawn_blocking(move || walk(&options, &text, hit_tx, &stop))
    };
    let mut collected: Vec<Collected> = Vec::new();
    let mut display_error = None;
    let mut dirty = false;
    let mut last = Instant::now() - FRAME_INTERVAL;
    let build = |collected: &mut [Collected], searching: bool, error, warning| {
        collected.sort_by(|a, b| a.key.cmp(&b.key));
        Snapshot {
            revision: query.revision,
            history_revision: 0,
            query: query.text.clone(),
            discovering: searching,
            matching: false,
            candidates: collected.len(),
            matched: collected.len(),
            results: collected.iter().map(|hit| hit.result.clone()).collect(),
            error,
            warning,
        }
    };
    loop {
        tokio::select! {
            biased;
            _ = job.cancelled() => { stop.cancel(); return; }
            hit = hit_rx.recv() => match hit {
                Some(hit) => {
                    if collected.len() >= options.limit { continue; }
                    collected.push(collect(
                        collected.len() as u64,
                        hit,
                        format.as_deref(),
                        &mut display_error,
                    ));
                    if collected.len() >= options.limit { stop.cancel(); }
                    if collected.len() == 1 || last.elapsed() >= FRAME_INTERVAL {
                        publish(build(&mut collected, true, None, display_error.clone()));
                        last = Instant::now();
                        dirty = false;
                    } else {
                        dirty = true;
                    }
                }
                None => break,
            },
            _ = tokio::time::sleep(FRAME_INTERVAL.saturating_sub(last.elapsed())), if dirty => {
                publish(build(&mut collected, true, None, display_error.clone()));
                last = Instant::now();
                dirty = false;
            }
        }
    }
    let error = walker.await.ok().and_then(Result::err);
    publish(build(&mut collected, false, error, display_error));
}

fn collect(
    id: u64,
    hit: Hit,
    format: Option<&DisplayFormat>,
    display_error: &mut Option<String>,
) -> Collected {
    let location = Location {
        line: u32::try_from(hit.line).unwrap_or(u32::MAX),
        column: u32::try_from(hit.column).unwrap_or(u32::MAX),
    };
    let mut text = format!("{}:{}: ", hit.relative, hit.line);
    let offset = text.len();
    text.push_str(&hit.content);
    let label = format.map_or_else(DisplayLabel::default, |format| {
        match format(&hit.relative, location, &hit.content) {
            Ok(label) => DisplayLabel::new(label, &text),
            Err(error) => {
                display_error.get_or_insert(error);
                DisplayLabel::default()
            }
        }
    });
    let mut ranges = hit.ranges;
    // Hit ranges start in the shown content, not in the prefixed default text.
    if let Some(label) = &label.text {
        if let Some(overlap) = LabelOverlap::new(&hit.content, label) {
            overlap.translate(&mut ranges);
        } else {
            ranges.clear();
        }
    } else {
        for (start, end) in &mut ranges {
            *start += offset;
            *end += offset;
        }
    }
    Collected {
        key: (hit.relative, hit.line),
        result: SearchMatch {
            candidate: Arc::new(Candidate {
                id,
                text,
                value: hit.path.as_os_str().as_encoded_bytes().to_vec(),
                file_target: false,
                size: None,
                modified: None,
                location: Some(location),
            }),
            label: label.text,
            label_styles: label.styles,
            score: 0,
            kind: MatchKind::Regex,
            ranges,
        },
    }
}

fn pattern(options: &GrepOptions, text: &str) -> String {
    match options.matcher {
        MatcherMode::Regex => text.to_string(),
        MatcherMode::Migemo | MatcherMode::FuzzyMigemo | MatcherMode::ExactMigemo => {
            migemo_pattern(text)
        }
        MatcherMode::Fuzzy | MatcherMode::Exact => regex::escape(text),
    }
}

fn insensitive(case: CaseSensitivity, text: &str) -> bool {
    case == CaseSensitivity::Ignore
        || (case == CaseSensitivity::Smart && !text.chars().any(char::is_uppercase))
}

fn walk(
    options: &GrepOptions,
    text: &str,
    hits: mpsc::Sender<Hit>,
    stop: &CancellationToken,
) -> Result<(), String> {
    let pattern = pattern(options, text);
    let insensitive = insensitive(options.case_sensitive, text);
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(insensitive)
        .build(&pattern)
        .map_err(|error| error.to_string())?;
    let finder = regex::RegexBuilder::new(&pattern)
        .case_insensitive(insensitive)
        .build()
        .map_err(|error| error.to_string())?;
    let root = std::path::absolute(&options.root).map_err(|error| error.to_string())?;
    let mut builder = WalkBuilder::new(&root);
    builder
        .hidden(!options.files.hidden)
        .ignore(options.files.respect_ignore)
        .git_ignore(options.files.respect_ignore)
        .git_global(options.files.respect_ignore)
        .git_exclude(options.files.respect_ignore)
        .max_filesize(Some(options.max_file_size))
        .threads(std::thread::available_parallelism().map_or(2, |n| n.get().min(8)))
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git");
    builder.build_parallel().run(|| {
        let (matcher, finder, hits, root) = (matcher.clone(), finder.clone(), hits.clone(), &root);
        let mut searcher = SearcherBuilder::new()
            .line_number(true)
            .binary_detection(BinaryDetection::quit(0))
            .build();
        Box::new(move |entry| {
            if stop.is_cancelled() {
                return WalkState::Quit;
            }
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                return WalkState::Continue;
            }
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned();
            let mut closed = false;
            let _ = searcher.search_path(
                &matcher,
                path,
                Lossy(|line, content| {
                    if stop.is_cancelled() {
                        return Ok(false);
                    }
                    let Some(hit) = make_hit(path, &relative, line, content, &finder) else {
                        return Ok(true);
                    };
                    closed = hits.blocking_send(hit).is_err();
                    Ok(!closed)
                }),
            );
            if closed || stop.is_cancelled() {
                WalkState::Quit
            } else {
                WalkState::Continue
            }
        })
    });
    Ok(())
}

fn make_hit(
    path: &std::path::Path,
    relative: &str,
    line: u64,
    content: &str,
    finder: &regex::Regex,
) -> Option<Hit> {
    let content = content.trim_end_matches(['\r', '\n']);
    let first = finder.find_iter(content).find(|hit| !hit.is_empty())?;
    let skipped = content.len() - content.trim_start().len();
    let shown = &content[skipped..];
    let mut end = shown.len().min(MAX_TEXT_BYTES);
    while !shown.is_char_boundary(end) {
        end -= 1;
    }
    let ranges = finder
        .find_iter(shown)
        .filter(|hit| !hit.is_empty() && hit.start() < end)
        .map(|hit| (hit.start(), hit.end().min(end)))
        .collect();
    Some(Hit {
        path: path.to_path_buf(),
        relative: relative.to_string(),
        line,
        column: first.start() + 1,
        content: shown[..end].to_string(),
        ranges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn settle(session: &GrepSession, revision: u64) -> Arc<Snapshot> {
        let mut rx = session.subscribe();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let snapshot = rx.borrow_and_update().clone();
                if snapshot.revision == revision && !snapshot.discovering {
                    return snapshot;
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("grep did not settle")
    }

    fn tree() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(
            root.path().join("a.txt"),
            "hello world\nnothing\n  indented hello\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("sub").join("b.txt"),
            "Hello again\n議事録 memo\n",
        )
        .unwrap();
        std::fs::write(root.path().join(".ignore"), "skipped.txt\n").unwrap();
        std::fs::write(root.path().join("skipped.txt"), "hello ignored\n").unwrap();
        std::fs::write(root.path().join("bin.dat"), b"hello\0binary").unwrap();
        root
    }

    fn start(root: &tempfile::TempDir, matcher: MatcherMode) -> GrepSession {
        GrepSession::start(GrepOptions {
            root: root.path().to_path_buf(),
            matcher,
            ..Default::default()
        })
    }

    fn lines(snapshot: &Snapshot) -> Vec<(String, u32, u32)> {
        snapshot
            .results
            .iter()
            .map(|hit| {
                let location = hit.candidate.location.unwrap();
                let text = &hit.candidate.text;
                (
                    text[..text.find(':').unwrap()].to_string(),
                    location.line,
                    location.column,
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn streams_sorted_hits_with_locations_and_highlights() {
        let root = tree();
        let session = start(&root, MatcherMode::Exact);
        let revision = session.set_query("hello");
        let snapshot = settle(&session, revision).await;
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(
            lines(&snapshot),
            [
                ("a.txt".to_string(), 1, 1),
                ("a.txt".to_string(), 3, 12),
                (format!("sub{sep}b.txt"), 1, 1),
            ]
        );
        let hit = &snapshot.results[1];
        assert_eq!(hit.candidate.text, "a.txt:3: indented hello");
        let (start, end) = hit.ranges[0];
        assert_eq!(&hit.display_text()[start..end], "hello");
        assert!(hit.candidate.value.ends_with(b"a.txt"));
    }

    #[tokio::test]
    async fn formatted_grep_projects_highlights_from_shown_content() {
        let root = tree();
        let session = GrepSession::start_with_display(
            GrepOptions {
                root: root.path().to_path_buf(),
                query: "hello".into(),
                matcher: MatcherMode::Exact,
                ..Default::default()
            },
            |path, location, text| {
                if location.line == 3 {
                    Ok(format!("{text} / {text}"))
                } else if path == "a.txt" {
                    Ok(format!(
                        "→ {path} [{},{}] {text}",
                        location.line, location.column
                    ))
                } else {
                    Err("cannot format hit".into())
                }
            },
        );
        let snapshot = settle(&session, 0).await;
        let hit = &snapshot.results[0];
        assert_eq!(hit.candidate.text, "a.txt:1: hello world");
        assert_eq!(hit.display_text(), "→ a.txt [1,1] hello world");
        let (start, end) = hit.ranges[0];
        assert_eq!(&hit.display_text()[start..end], "hello");
        let ambiguous = &snapshot.results[1];
        assert_eq!(ambiguous.display_text(), "indented hello / indented hello");
        assert!(ambiguous.ranges.is_empty());
        let fallback = &snapshot.results[2];
        assert_eq!(fallback.display_text(), fallback.candidate.text);
        let (start, end) = fallback.ranges[0];
        assert_eq!(&fallback.display_text()[start..end], "Hello");
        assert_eq!(snapshot.error.as_deref(), None);
        assert_eq!(snapshot.warning.as_deref(), Some("cannot format hit"));
    }

    #[tokio::test]
    async fn styled_grep_preserves_styles_and_highlights_on_original_text() {
        use crate::{LabelSpan, LabelStyle};

        let root = tree();
        let session = GrepSession::start_with_styled_display(
            GrepOptions {
                root: root.path().to_path_buf(),
                query: "hello".into(),
                matcher: MatcherMode::Exact,
                ..Default::default()
            },
            |path, location, text| {
                Ok(StyledLabel {
                    text: format!("{path}:{}: {text}", location.line),
                    styles: vec![LabelSpan {
                        start: 0,
                        end: path.len(),
                        style: LabelStyle::Accent,
                    }],
                })
            },
        );
        let snapshot = settle(&session, 0).await;
        let hit = &snapshot.results[0];
        assert_eq!(hit.display_text(), "a.txt:1: hello world");
        let [span] = hit.display_styles() else {
            panic!("expected one styled range");
        };
        assert_eq!(span.style, LabelStyle::Accent);
        assert_eq!(&hit.display_text()[span.start..span.end], "a.txt");
        let (start, end) = hit.ranges[0];
        assert_eq!(&hit.display_text()[start..end], "hello");
    }

    #[tokio::test]
    async fn smart_case_regex_and_invalid_pattern() {
        let root = tree();
        let session = start(&root, MatcherMode::Regex);
        let revision = session.set_query("Hello");
        assert_eq!(settle(&session, revision).await.matched, 1);
        let revision = session.set_query(r"w.rld$|memo");
        assert_eq!(settle(&session, revision).await.matched, 2);
        let revision = session.set_query("[");
        let snapshot = settle(&session, revision).await;
        assert!(snapshot.error.as_deref().is_some());
        assert_eq!(snapshot.warning.as_deref(), None);
        assert!(snapshot.results.is_empty());
    }

    #[tokio::test]
    async fn migemo_finds_japanese_from_romaji() {
        let root = tree();
        let session = start(&root, MatcherMode::Migemo);
        let revision = session.set_query("giji");
        let snapshot = settle(&session, revision).await;
        assert_eq!(snapshot.results.len(), 1);
        let hit = &snapshot.results[0];
        let (start, end) = hit.ranges[0];
        assert!(hit.display_text()[start..end].starts_with("議事"));
    }

    #[tokio::test]
    async fn newer_query_supersedes_and_empty_query_is_idle() {
        let root = tree();
        let session = start(&root, MatcherMode::Exact);
        let first = session.set_query("hello");
        let second = session.set_query("memo");
        assert!(second > first);
        let snapshot = settle(&session, second).await;
        assert_eq!(snapshot.query, "memo");
        assert_eq!(snapshot.matched, 1);
        let revision = session.set_query("");
        let snapshot = settle(&session, revision).await;
        assert!(snapshot.results.is_empty() && snapshot.error.is_none());
    }

    #[tokio::test]
    async fn limit_stops_the_search() {
        let root = tempfile::tempdir().unwrap();
        for i in 0..50 {
            std::fs::write(root.path().join(format!("f{i}.txt")), "needle\n").unwrap();
        }
        let session = GrepSession::start(GrepOptions {
            root: root.path().to_path_buf(),
            matcher: MatcherMode::Exact,
            limit: 5,
            ..Default::default()
        });
        let revision = session.set_query("needle");
        assert_eq!(settle(&session, revision).await.results.len(), 5);
    }
}
