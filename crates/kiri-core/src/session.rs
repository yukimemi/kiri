use crate::{
    Candidate, HistoryMap, SearchMatch, Snapshot, StyledLabel,
    display::{DisplayLabel, LabelOverlap},
    matcher::{CaseSensitivity, MatcherMode, MatcherState, Prepared, requires_migemo},
    provider::ProviderEvent,
    sorter::{SortOrder, TopResults},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, watch},
};
use tokio_util::sync::CancellationToken;

const INPUT_CAPACITY: usize = 256;
const BATCH: usize = 256;
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const MATCH_SLICE: Duration = Duration::from_millis(2);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionOptions {
    pub query: String,
    pub matcher: MatcherMode,
    pub case_sensitive: CaseSensitivity,
    pub sort: SortOrder,
    pub empty_query_sort: SortOrder,
    pub limit: Option<usize>,
    pub history_weight: f64,
}
impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            matcher: MatcherMode::default(),
            case_sensitive: CaseSensitivity::default(),
            sort: SortOrder::default(),
            empty_query_sort: "recency:desc, alphabetical:asc"
                .parse()
                .expect("valid default"),
            limit: Some(100),
            history_weight: 0.2,
        }
    }
}

#[derive(Clone)]
struct Query {
    revision: u64,
    text: String,
}
#[derive(Clone)]
struct History {
    revision: u64,
    stats: Arc<HistoryMap>,
}

type DisplayFormat = Box<dyn FnMut(&Candidate) -> Result<StyledLabel, String> + Send>;

struct Display {
    format: DisplayFormat,
    labels: HashMap<u64, Result<Label, String>>,
}

struct Label {
    rendered: DisplayLabel,
    overlap: Option<LabelOverlap>,
}

impl Display {
    fn label(&mut self, candidate: &Candidate) -> Result<&Label, &String> {
        self.labels
            .entry(candidate.id)
            .or_insert_with(|| {
                let rendered = DisplayLabel::new((self.format)(candidate)?, &candidate.text);
                let overlap = rendered
                    .text
                    .as_deref()
                    .and_then(|text| LabelOverlap::new(&candidate.text, text));
                Ok(Label { rendered, overlap })
            })
            .as_ref()
    }
}

pub struct Session {
    query: watch::Sender<Query>,
    history: watch::Sender<History>,
    snapshots: watch::Receiver<Arc<Snapshot>>,
    cancel: CancellationToken,
}
impl Session {
    /// Start a search in the current Tokio runtime. Dropping the input sender
    /// signals discovery completion; dropping the session cancels all work.
    pub fn start(options: SessionOptions) -> (Self, mpsc::Sender<ProviderEvent>) {
        Self::start_inner(options, None)
    }

    /// Format labels when publishing results, leaving matching, ranking and
    /// candidates unchanged. On failure, use the original label and report a
    /// warning in the snapshot.
    pub fn start_with_display(
        options: SessionOptions,
        mut format: impl FnMut(&str) -> Result<String, String> + Send + 'static,
    ) -> (Self, mpsc::Sender<ProviderEvent>) {
        Self::start_with_styled_display(options, move |text| format(text).map(StyledLabel::plain))
    }

    /// Like [`Self::start_with_display`], with styles on the displayed text.
    /// Empty, invalid UTF-8 and overlapping spans are discarded.
    pub fn start_with_styled_display(
        options: SessionOptions,
        mut format: impl FnMut(&str) -> Result<StyledLabel, String> + Send + 'static,
    ) -> (Self, mpsc::Sender<ProviderEvent>) {
        Self::start_with_candidate_display(options, move |candidate| format(&candidate.text))
    }

    /// Like [`Self::start_with_styled_display`], with the original candidate
    /// available to the formatter so it can distinguish the label and action.
    pub fn start_with_candidate_display(
        options: SessionOptions,
        format: impl FnMut(&Candidate) -> Result<StyledLabel, String> + Send + 'static,
    ) -> (Self, mpsc::Sender<ProviderEvent>) {
        Self::start_inner(options, Some(Box::new(format)))
    }

    fn start_inner(
        options: SessionOptions,
        format: Option<DisplayFormat>,
    ) -> (Self, mpsc::Sender<ProviderEvent>) {
        let initial_query = Query {
            revision: 0,
            text: options.query.clone(),
        };
        let initial_history = History {
            revision: 0,
            stats: Arc::new(HistoryMap::new()),
        };
        let (query, query_rx) = watch::channel(initial_query.clone());
        let (history, history_rx) = watch::channel(initial_history.clone());
        let (input, input_rx) = mpsc::channel(INPUT_CAPACITY);
        let (snapshot_tx, snapshots) = watch::channel(Arc::new(Snapshot {
            revision: 0,
            history_revision: 0,
            query: options.query.clone(),
            discovering: true,
            matching: true,
            candidates: 0,
            matched: 0,
            results: Vec::new(),
            error: None,
            warning: None,
        }));
        let cancel = CancellationToken::new();
        let actor_cancel = cancel.clone();
        let handle = Handle::current();
        let (compile_tx, compile_rx) = compiler(options.matcher, options.case_sensitive);
        tokio::task::spawn_blocking(move || {
            handle.block_on(async move {
                let mut actor = Actor::new(
                    options,
                    initial_query,
                    initial_history,
                    compile_tx,
                    snapshot_tx,
                    format,
                );
                actor
                    .run(query_rx, history_rx, input_rx, compile_rx, actor_cancel)
                    .await;
            });
        });
        (
            Self {
                query,
                history,
                snapshots,
                cancel,
            },
            input,
        )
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
    pub fn set_history(&self, stats: Arc<HistoryMap>) -> u64 {
        let mut revision = 0;
        self.history.send_modify(|state| {
            state.revision += 1;
            revision = state.revision;
            state.stats = stats;
        });
        revision
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Clone)]
struct CompiledMigemo {
    revision: u64,
    plan: Result<Arc<Prepared>, String>,
}
type CompileRequest = watch::Sender<Option<Query>>;
type CompileResponse = watch::Receiver<Option<CompiledMigemo>>;

/// A single latest-wins preparation lane per Migemo-capable session. Rapid
/// typing cannot accumulate one expensive dictionary/regex task per key.
fn compiler(mode: MatcherMode, case: CaseSensitivity) -> (Option<CompileRequest>, CompileResponse) {
    let (requests, mut rx) = watch::channel::<Option<Query>>(None);
    let (results, response) = watch::channel(None);
    if !mode.includes_migemo() {
        return (None, response);
    }
    let runtime = Handle::current();
    tokio::task::spawn_blocking(move || {
        while runtime.block_on(rx.changed()).is_ok() {
            let request = rx.borrow_and_update().clone();
            let Some(query) = request else {
                continue;
            };
            let plan = Prepared::compile(&query.text, mode, case, true).map(Arc::new);
            if rx
                .borrow()
                .as_ref()
                .is_some_and(|latest| latest.revision == query.revision)
            {
                results.send_replace(Some(CompiledMigemo {
                    revision: query.revision,
                    plan,
                }));
            }
        }
    });
    (Some(requests), response)
}

struct Actor {
    options: SessionOptions,
    query: Query,
    history: History,
    candidates: Vec<Arc<Candidate>>,
    display: Option<Display>,
    source_closed: bool,
    source_error: Option<String>,
    query_error: Option<String>,
    plan: Option<Arc<Prepared>>,
    compiler: Option<CompileRequest>,
    migemo_pending: bool,
    matcher: MatcherState,
    cursor: usize,
    matched: usize,
    top: TopResults,
    snapshots: watch::Sender<Arc<Snapshot>>,
    dirty: bool,
    last_publish: Instant,
    published_result: bool,
}
impl Actor {
    fn new(
        options: SessionOptions,
        query: Query,
        history: History,
        compiler: Option<CompileRequest>,
        snapshots: watch::Sender<Arc<Snapshot>>,
        format: Option<DisplayFormat>,
    ) -> Self {
        let top = TopResults::new(options.limit, options.sort.clone(), options.history_weight);
        let mut actor = Self {
            options,
            query: query.clone(),
            history,
            candidates: Vec::new(),
            display: format.map(|format| Display {
                format,
                labels: HashMap::new(),
            }),
            source_closed: false,
            source_error: None,
            query_error: None,
            plan: None,
            compiler,
            migemo_pending: false,
            matcher: MatcherState::new(),
            cursor: 0,
            matched: 0,
            top,
            snapshots,
            dirty: true,
            last_publish: Instant::now() - FRAME_INTERVAL,
            published_result: false,
        };
        actor.apply_query(query);
        actor
    }
    fn reset_scan(&mut self) {
        self.cursor = 0;
        self.matched = 0;
        let order = if self.query.text.trim().is_empty() {
            &self.options.empty_query_sort
        } else {
            &self.options.sort
        };
        self.top = TopResults::new(
            self.options.limit,
            order.clone(),
            self.options.history_weight,
        );
        self.dirty = true;
    }
    fn apply_query(&mut self, query: Query) {
        self.query = query;
        self.published_result = false;
        self.last_publish = Instant::now() - FRAME_INTERVAL;
        self.query_error = None;
        match Prepared::compile(
            &self.query.text,
            self.options.matcher,
            self.options.case_sensitive,
            false,
        ) {
            Ok(plan) => self.plan = Some(Arc::new(plan)),
            Err(error) => {
                self.plan = None;
                self.query_error = Some(error);
            }
        }
        self.migemo_pending =
            self.query_error.is_none() && requires_migemo(&self.query.text, self.options.matcher);
        if let Some(compiler) = &self.compiler {
            compiler.send_replace(self.migemo_pending.then(|| self.query.clone()));
        }
        self.reset_scan();
    }
    fn apply_history(&mut self, history: History) {
        self.history = history;
        self.reset_scan();
    }
    fn apply_compiled(&mut self, result: CompiledMigemo) {
        if result.revision != self.query.revision || !self.migemo_pending {
            return;
        }
        self.migemo_pending = false;
        match result.plan {
            Ok(plan) => {
                self.plan = Some(plan);
                self.reset_scan();
            }
            Err(error) => {
                self.query_error = Some(error);
                self.dirty = true;
            }
        }
    }
    fn add(&mut self, event: ProviderEvent) {
        match event {
            ProviderEvent::Candidate(input) => {
                let id = self.candidates.len() as u64;
                self.candidates
                    .push(Arc::new(Candidate::from_input(id, input)));
            }
            ProviderEvent::Error(error) => self.source_error = Some(error),
        }
        self.dirty = true;
    }
    fn end_source(&mut self) {
        self.source_closed = true;
        self.dirty = true;
    }
    fn has_work(&self) -> bool {
        self.cursor < self.candidates.len()
    }
    fn scan(&mut self) {
        if !self.has_work() {
            return;
        }
        let Some(plan) = &self.plan else {
            self.cursor = self.candidates.len();
            self.dirty = true;
            return;
        };
        let deadline = Instant::now() + MATCH_SLICE;
        let end = self.candidates.len().min(self.cursor + BATCH);
        while self.cursor < end {
            let candidate = &self.candidates[self.cursor];
            if let Some(info) = self.matcher.score(plan, &candidate.text) {
                self.matched += 1;
                let history = self.history.stats.get(&candidate.value).copied();
                self.top.insert(candidate, info, history);
            }
            self.cursor += 1;
            if self.cursor.is_multiple_of(16) && Instant::now() >= deadline {
                break;
            }
        }
        self.dirty = true;
    }
    fn publish(&mut self) {
        if !self.dirty {
            return;
        }
        let matching = self.has_work() || self.migemo_pending;
        let settled = self.source_closed && !matching;
        let useful = self.options.limit.is_some_and(|limit| limit > 0)
            && self.matched > 0
            && !self.published_result;
        if !settled && !useful && self.last_publish.elapsed() < FRAME_INTERVAL {
            return;
        }
        let mut display_error = None;
        let plan = self.options.limit.and(self.plan.as_deref());
        // An unlimited noninteractive filter needs only the final ordered results.
        let results = if self.options.limit.is_none() && !settled {
            Vec::new()
        } else {
            self.top
                .sorted()
                .into_iter()
                .map(|ranked| {
                    let (label, label_styles, overlap) = match self
                        .display
                        .as_mut()
                        .map(|display| display.label(&ranked.candidate))
                    {
                        Some(Ok(label)) => (
                            label.rendered.text.clone(),
                            label.rendered.styles.clone(),
                            label.overlap.as_ref(),
                        ),
                        Some(Err(error)) => {
                            display_error.get_or_insert_with(|| error.clone());
                            (None, None, None)
                        }
                        None => (None, None, None),
                    };
                    let mut ranges = plan
                        .filter(|_| label.is_none() || overlap.is_some() || label_styles.is_some())
                        .map_or_else(Vec::new, |plan| {
                            self.matcher.ranges(plan, &ranked.candidate.text)
                        });
                    if let Some(overlap) = overlap {
                        overlap.translate(&mut ranges);
                    } else if let (Some(label), Some(styles)) = (&label, &label_styles) {
                        ranges = LabelOverlap::translate_parts(
                            &ranked.candidate.text,
                            label,
                            styles,
                            &ranges,
                        );
                    }
                    SearchMatch {
                        candidate: ranked.candidate.clone(),
                        label,
                        label_styles,
                        score: ranked.info.score,
                        kind: ranked.info.kind,
                        ranges,
                    }
                })
                .collect::<Vec<_>>()
        };
        self.published_result |= !results.is_empty();
        self.snapshots.send_replace(Arc::new(Snapshot {
            revision: self.query.revision,
            history_revision: self.history.revision,
            query: self.query.text.clone(),
            discovering: !self.source_closed,
            matching,
            candidates: self.candidates.len(),
            matched: self.matched,
            results,
            error: self
                .query_error
                .as_ref()
                .or(self.source_error.as_ref())
                .cloned(),
            warning: display_error,
        }));
        self.dirty = false;
        self.last_publish = Instant::now();
    }
    async fn run(
        &mut self,
        mut query: watch::Receiver<Query>,
        mut history: watch::Receiver<History>,
        mut input: mpsc::Receiver<ProviderEvent>,
        mut compiled: CompileResponse,
        cancel: CancellationToken,
    ) {
        loop {
            if cancel.is_cancelled() {
                break;
            }
            if query.has_changed().unwrap_or(false) {
                self.apply_query(query.borrow_and_update().clone());
            }
            if history.has_changed().unwrap_or(false) {
                self.apply_history(history.borrow_and_update().clone());
            }
            if compiled.has_changed().unwrap_or(false)
                && let Some(result) = compiled.borrow_and_update().clone()
            {
                self.apply_compiled(result);
            }
            if !self.source_closed {
                for _ in 0..BATCH {
                    match input.try_recv() {
                        Ok(event) => self.add(event),
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            self.end_source();
                            break;
                        }
                    }
                }
            }
            self.scan();
            self.publish();
            if self.has_work() || (!self.source_closed && !input.is_empty()) {
                continue;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                result = query.changed() => { if result.is_err() { break; } self.apply_query(query.borrow_and_update().clone()); },
                result = history.changed() => { if result.is_ok() { self.apply_history(history.borrow_and_update().clone()); } },
                result = compiled.changed(), if self.compiler.is_some() => {
                    if result.is_ok() && let Some(result) = compiled.borrow_and_update().clone() { self.apply_compiled(result); }
                },
                event = input.recv(), if !self.source_closed => match event { Some(event) => self.add(event), None => self.end_source() },
                _ = tokio::time::sleep(FRAME_INTERVAL.saturating_sub(self.last_publish.elapsed())), if self.dirty => {},
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CandidateInput, FilesOptions, HistoryStats, spawn_files};
    use std::path::PathBuf;

    async fn wait_for(
        rx: &mut watch::Receiver<Arc<Snapshot>>,
        condition: impl Fn(&Snapshot) -> bool,
    ) -> Arc<Snapshot> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = rx.borrow_and_update().clone();
                if condition(&snapshot) {
                    return snapshot;
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("snapshot did not arrive")
    }
    async fn send(input: &mpsc::Sender<ProviderEvent>, text: &str) {
        input
            .send(ProviderEvent::Candidate(CandidateInput::new(
                text,
                text.as_bytes().to_vec(),
            )))
            .await
            .unwrap();
    }
    fn names(snapshot: &Snapshot) -> Vec<&str> {
        snapshot
            .results
            .iter()
            .map(SearchMatch::display_text)
            .collect()
    }

    #[tokio::test]
    async fn top_k_is_progressive_and_not_truncated_by_fuzzy_score() {
        let (session, input) = Session::start(SessionOptions {
            matcher: MatcherMode::Fuzzy,
            query: "a".into(),
            sort: "alphabetical".parse().unwrap(),
            limit: Some(2),
            ..Default::default()
        });
        let mut rx = session.subscribe();
        send(&input, "za").await;
        let early = wait_for(&mut rx, |s| s.discovering && !s.results.is_empty()).await;
        assert_eq!(names(&early), ["za"]);
        send(&input, "ba").await;
        send(&input, "a----").await;
        send(&input, "no match").await;
        drop(input);
        let final_state = wait_for(&mut rx, |s| !s.discovering && !s.matching).await;
        assert_eq!(names(&final_state), ["a----", "ba"]);
        assert_eq!(final_state.matched, 4);
    }
    #[tokio::test]
    async fn labels_preserve_original_text_and_only_project_unambiguous_ranges() {
        let (session, input) = Session::start_with_display(
            SessionOptions {
                matcher: MatcherMode::Exact,
                query: "é/日".into(),
                sort: "alphabetical".parse().unwrap(),
                ..Default::default()
            },
            |text| {
                if text.starts_with('a') {
                    Ok(text[text.find('/').unwrap()..].to_owned())
                } else if text.starts_with('b') {
                    Ok(format!("{text} {text}"))
                } else {
                    Err("cannot format label".into())
                }
            },
        );
        let mut rx = session.subscribe();
        send(&input, "aé/日.md").await;
        send(&input, "bé/日.md").await;
        send(&input, "cé/日.md").await;
        drop(input);
        let snapshot = wait_for(&mut rx, |s| !s.discovering && !s.matching).await;
        assert_eq!(
            names(&snapshot),
            ["/日.md", "bé/日.md bé/日.md", "cé/日.md"]
        );
        let clipped = &snapshot.results[0];
        assert_eq!(clipped.candidate.text, "aé/日.md");
        assert_eq!(clipped.ranges, [(0, 4)]);
        assert!(snapshot.results[1].ranges.is_empty());
        assert_eq!(snapshot.results[2].ranges, [(1, 7)]);
        assert_eq!(snapshot.error.as_deref(), None);
        assert_eq!(snapshot.warning.as_deref(), Some("cannot format label"));
    }

    #[tokio::test]
    async fn styles_survive_original_text_and_exclude_invalid_spans() {
        use crate::{LabelSpan, LabelStyle};

        let name = LabelSpan {
            start: 0,
            end: 2,
            style: LabelStyle::Accent,
        };
        let suffix = LabelSpan {
            start: 5,
            end: 6,
            style: LabelStyle::Muted,
        };
        let (session, input) = Session::start_with_styled_display(
            SessionOptions {
                matcher: MatcherMode::Exact,
                query: "日".into(),
                ..Default::default()
            },
            move |text| {
                Ok(StyledLabel {
                    text: text.to_owned(),
                    styles: vec![
                        suffix,
                        LabelSpan {
                            start: 0,
                            end: 1,
                            style: LabelStyle::Muted,
                        },
                        LabelSpan {
                            start: 0,
                            end: 5,
                            style: LabelStyle::Muted,
                        },
                        LabelSpan {
                            start: 2,
                            end: 2,
                            style: LabelStyle::Muted,
                        },
                        name,
                    ],
                })
            },
        );
        let mut rx = session.subscribe();
        send(&input, "é日a").await;
        drop(input);

        let snapshot = wait_for(&mut rx, |s| !s.discovering && !s.matching).await;
        let result = &snapshot.results[0];
        assert_eq!(result.display_text(), "é日a");
        assert_eq!(result.display_styles(), [name, suffix]);
        assert_eq!(result.ranges, [(2, 5)]);
        assert_eq!(result.candidate.value, "é日a".as_bytes());
    }

    #[tokio::test]
    async fn provider_errors_remain_readable_as_optional_string_slices() {
        let (session, input) = Session::start(SessionOptions::default());
        let mut rx = session.subscribe();
        input
            .send(ProviderEvent::Error("discovery failed".into()))
            .await
            .unwrap();
        drop(input);

        let snapshot = wait_for(&mut rx, |s| !s.discovering && !s.matching).await;
        let error: Option<&str> = snapshot.error.as_deref();
        assert_eq!(error, Some("discovery failed"));
        assert_eq!(snapshot.warning.as_deref(), None);
    }

    #[tokio::test]
    async fn changing_query_reuses_candidates_and_rejects_stale_results() {
        let (session, input) = Session::start(SessionOptions {
            matcher: MatcherMode::Fuzzy,
            ..Default::default()
        });
        let mut rx = session.subscribe();
        send(&input, "alpha").await;
        send(&input, "beta").await;
        let old = session.set_query("alpha");
        let new = session.set_query("beta");
        assert!(new > old);
        send(&input, "betamax").await;
        drop(input);
        let snapshot = wait_for(&mut rx, |s| {
            s.revision == new && !s.discovering && !s.matching
        })
        .await;
        assert_eq!(names(&snapshot), ["beta", "betamax"]);
        assert_eq!(snapshot.candidates, 3);
    }
    #[tokio::test]
    async fn late_history_reranks_existing_candidates() {
        let (session, input) = Session::start(SessionOptions {
            matcher: MatcherMode::Fuzzy,
            limit: Some(1),
            ..Default::default()
        });
        let mut rx = session.subscribe();
        send(&input, "alpha").await;
        send(&input, "beta").await;
        drop(input);
        let before = wait_for(&mut rx, |s| !s.discovering && !s.matching).await;
        assert_eq!(names(&before), ["alpha"]);
        let revision = session.set_history(Arc::new(HistoryMap::from([(
            b"beta".to_vec(),
            HistoryStats {
                last_selected: 10,
                frequency: 5,
                frecency: 3.0,
            },
        )])));
        let after = wait_for(&mut rx, |s| {
            s.history_revision == revision && !s.matching && !s.discovering
        })
        .await;
        assert_eq!(names(&after), ["beta"]);
        assert_eq!(after.revision, before.revision);
    }
    #[tokio::test]
    async fn migemo_composite_and_unlimited_results() {
        let (session, input) = Session::start(SessionOptions {
            query: "giji".into(),
            limit: None,
            ..Default::default()
        });
        let mut rx = session.subscribe();
        send(&input, "議事録.md").await;
        send(&input, "good_item_join_index").await;
        send(&input, "README.md").await;
        drop(input);
        let final_state = wait_for(&mut rx, |s| !s.discovering && !s.matching).await;
        assert_eq!(names(&final_state), ["議事録.md", "good_item_join_index"]);
    }
    #[tokio::test]
    async fn files_discovery_respects_ignore_and_cancels_on_close() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".ignore"), "excluded.txt\n").unwrap();
        std::fs::write(root.path().join("excluded.txt"), "").unwrap();
        std::fs::write(root.path().join("included.txt"), "abc").unwrap();
        let (session, input) = Session::start(SessionOptions {
            matcher: MatcherMode::Fuzzy,
            ..Default::default()
        });
        let mut rx = session.subscribe();
        spawn_files(
            PathBuf::from(root.path()),
            FilesOptions {
                metadata: true,
                ..Default::default()
            },
            input,
        );
        let final_state = wait_for(&mut rx, |s| !s.discovering && !s.matching).await;
        assert_eq!(names(&final_state), ["included.txt"]);
        assert_eq!(final_state.results[0].candidate.size, Some(3));
        let (session, input) = Session::start(SessionOptions::default());
        drop(session);
        tokio::time::timeout(Duration::from_secs(2), input.closed())
            .await
            .unwrap();
    }
}
