mod preset;
mod preview;
mod search;
mod theme;

pub use kiri_core;
pub use kiri_protocol::ResumeSelection;
pub use preset::{HexColor, ThemeConfig, ThemePreset};
pub use ratatui;
pub use search::{HistoryReceiver, Search};
pub use theme::Theme;

use std::{
    borrow::Cow,
    io::{self, BufWriter, IsTerminal},
    sync::Arc,
    time::{Duration, Instant},
};

use std::{ffi::OsStr, path::PathBuf};

use anyhow::{Context, Result};
use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    style::Colored,
    terminal::{
        Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
        enable_raw_mode,
    },
};
use kiri_core::{Candidate, LabelStyle, SearchMatch, Snapshot};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    style::Style,
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
};
use tokio::{runtime::Handle, sync::oneshot::error::TryRecvError};
use unicode_width::UnicodeWidthChar;

use preview::{Pane, SCROLL_STEP};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum InputMode {
    #[default]
    Insert,
    Normal,
}

/// The path of a files/grep candidate value (the raw bytes of an OS path).
pub fn value_path(value: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(value))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(OsStr::new(&*String::from_utf8_lossy(value)))
    }
}
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        anyhow::ensure!(
            io::stderr().is_terminal(),
            "interactive mode requires a terminal on stderr"
        );
        enable_raw_mode()
            .context("enabling terminal input (use --filter for non-interactive input)")?;
        let guard = Self;
        execute!(
            io::stderr(),
            EnterAlternateScreen,
            Clear(ClearType::All),
            Hide
        )
        .context("opening interactive terminal")?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stderr(), LeaveAlternateScreen);
        let _ = execute!(io::stderr(), Show);
        let _ = disable_raw_mode();
    }
}

#[derive(Default)]
struct Query {
    text: String,
    cursor: usize,
}

impl Query {
    fn new(text: String) -> Self {
        Self {
            cursor: text.len(),
            text,
        }
    }

    fn insert(&mut self, value: &str) {
        self.text.insert_str(self.cursor, value);
        self.cursor += value.len();
    }

    fn left(&mut self) {
        if let Some((index, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = index;
        }
    }

    fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    fn backspace(&mut self) -> bool {
        let end = self.cursor;
        self.left();
        if self.cursor == end {
            return false;
        }
        self.text.drain(self.cursor..end);
        true
    }

    fn delete(&mut self) -> bool {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.text.drain(self.cursor..self.cursor + c.len_utf8());
            true
        } else {
            false
        }
    }

    fn delete_word(&mut self) -> bool {
        let end = self.cursor;
        let prefix = &self.text[..end];
        self.cursor = prefix
            .trim_end()
            .rfind(char::is_whitespace)
            .map_or(0, |i| i + prefix[i..].chars().next().unwrap().len_utf8());
        self.text.drain(self.cursor..end);
        self.cursor != end
    }

    fn viewport(&self, width: u16) -> (&str, u16) {
        let mut start = self.cursor;
        let mut column = 0;
        for (index, c) in self.text[..self.cursor].char_indices().rev() {
            let next = column + c.width().unwrap_or(0);
            if next >= usize::from(width) {
                break;
            }
            column = next;
            start = index;
        }
        (&self.text[start..], column as u16)
    }
}

#[derive(Default)]
struct Selection {
    index: Option<usize>,
    // Until navigation/marking, follow the best match rather than pinning the first result.
    anchor: Option<u64>,
    // Keep the saved identity throughout the initial query's progressive results.
    resume: Option<ResumeSelection>,
}

impl Selection {
    fn refresh(&mut self, results: &[SearchMatch]) {
        self.index = if results.is_empty() {
            None
        } else if let Some(saved) = &self.resume {
            Some(
                results
                    .iter()
                    .position(|r| matches_resume(saved, &r.candidate))
                    .unwrap_or(0),
            )
        } else if let Some(id) = self.anchor {
            Some(
                results
                    .iter()
                    .position(|r| r.candidate.id == id)
                    .unwrap_or_else(|| self.index.unwrap_or(0).min(results.len() - 1)),
            )
        } else {
            Some(0)
        };
    }

    fn navigate(&mut self, results: &[SearchMatch], delta: isize) {
        if !results.is_empty() {
            let index = self
                .index
                .unwrap_or(0)
                .saturating_add_signed(delta)
                .min(results.len() - 1);
            self.index = Some(index);
            self.resume = None;
            self.anchor = Some(results[index].candidate.id);
        }
    }
}

fn matches_resume(saved: &ResumeSelection, candidate: &Candidate) -> bool {
    candidate.value == saved.value.as_bytes()
        && candidate.location.map(|loc| loc.line) == saved.line
        && candidate.location.map(|loc| loc.column) == saved.column
}

fn resume_selection(candidate: &Candidate) -> Option<ResumeSelection> {
    Some(ResumeSelection {
        value: std::str::from_utf8(&candidate.value).ok()?.to_owned(),
        line: candidate.location.map(|loc| loc.line),
        column: candidate.location.map(|loc| loc.column),
    })
}

pub struct Outcome {
    pub query: String,
    pub selected: Option<ResumeSelection>,
    pub preview: Option<bool>,
    pub accepted: Option<Vec<Arc<Candidate>>>,
    pub savable: bool,
}

#[derive(Default)]
pub struct Options {
    pub multi: bool,
    /// Label displayed above the query (defaults to "Query").
    pub prompt: Option<String>,
    /// Custom preview provider, executed off the UI thread.
    pub preview_provider: Option<PreviewProvider>,
    pub previewable: bool,
    /// Only preview candidates whose original value is an explicit file target.
    pub preview_file_targets_only: bool,
    pub preview: Option<bool>,
    pub selected: Option<ResumeSelection>,
    pub initial_mode: InputMode,
    /// Colors; defaults to [`Theme::default`].
    pub theme: Theme,
}

/// A preview provider receives the candidate's original value and window options.
/// Callbacks run on dedicated threads and may outlive the picker if blocked.
/// They do not prevent Tokio runtime shutdown.
pub type PreviewProvider =
    Arc<dyn Fn(&[u8], kiri_core::PreviewOptions) -> kiri_core::Preview + Send + Sync>;

/// Select from arbitrary candidates without starting an external process.
/// Requires a Tokio runtime and a terminal on stderr. Cancellation returns `None`
/// in `Outcome::accepted`. Candidates are streamed while the picker is open.
/// Await this operation until the user exits; dropping the future does not stop
/// the blocking terminal event loop.
/// A blocked candidate iterator may outlive the picker until its next call returns,
/// but does not prevent Tokio runtime shutdown.
pub async fn select<I>(
    items: I,
    session: kiri_core::SessionOptions,
    options: Options,
) -> Result<Outcome>
where
    I: IntoIterator<Item = kiri_core::CandidateInput>,
    I::IntoIter: Send + 'static,
{
    let (search, input) = kiri_core::Session::start(session);
    spawn_candidates(items.into_iter(), input)?;
    tokio::task::spawn_blocking(move || run(&search, None, options))
        .await
        .context("terminal picker task failed")?
}

fn spawn_candidates(
    items: impl Iterator<Item = kiri_core::CandidateInput> + Send + 'static,
    input: tokio::sync::mpsc::Sender<kiri_core::ProviderEvent>,
) -> Result<()> {
    std::thread::Builder::new()
        .name("kiri-candidates".into())
        .spawn(move || {
            for item in items {
                if input
                    .blocking_send(kiri_core::ProviderEvent::Candidate(item))
                    .is_err()
                {
                    break;
                }
            }
        })
        .context("starting candidate reader")?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum KeyAction {
    None,
    QueryChanged,
    Accept,
    Cancel,
}

struct Finder {
    query: Query,
    mode: InputMode,
    pending_g: bool,
    revision: u64,
    snapshot: Option<Arc<Snapshot>>,
    selection: Selection,
    marked: Vec<Arc<Candidate>>,
    multi: bool,
    offset: usize,
    page: usize,
    /// Present when candidates can be previewed (files and grep hits).
    pane: Option<Pane>,
    prompt: Option<String>,
    theme: Theme,
}

impl Finder {
    fn new(
        snapshot: Arc<Snapshot>,
        multi: bool,
        pane: Option<Pane>,
        resume: Option<ResumeSelection>,
        mode: InputMode,
    ) -> Self {
        let mut selection = Selection {
            resume,
            ..Default::default()
        };
        selection.refresh(&snapshot.results);
        Self {
            query: Query::new(snapshot.query.clone()),
            mode,
            pending_g: false,
            revision: snapshot.revision,
            snapshot: Some(snapshot),
            selection,
            marked: Vec::new(),
            multi,
            offset: 0,
            page: 1,
            pane,
            prompt: None,
            theme: Theme::default(),
        }
    }

    fn update(&mut self, snapshot: Arc<Snapshot>) -> bool {
        if snapshot.revision != self.revision {
            return false;
        }
        self.selection.refresh(&snapshot.results);
        self.snapshot = Some(snapshot);
        true
    }

    fn set_query(&mut self, search: &impl Search) {
        self.revision = search.set_query(self.query.text.clone());
        // Never render or accept results for the previous query revision.
        self.snapshot = None;
        self.selection.resume = None;
    }

    /// Point the pane at the selected candidate for this snapshot revision and
    /// collect finished reads. Returns whether the preview needs a redraw.
    fn sync_preview(&mut self, width: u16, now: Instant) -> bool {
        let Some(pane) = &mut self.pane else {
            return false;
        };
        let selected = if pane.visible(width) {
            self.snapshot.as_ref().and_then(|snapshot| {
                let item = snapshot.results.get(self.selection.index?)?;
                Some(((item.candidate.id, snapshot.revision), &*item.candidate))
            })
        } else {
            None
        };
        pane.want(selected, now);
        pane.poll(now)
    }
    fn navigate(&mut self, delta: isize) {
        if let Some(snapshot) = &self.snapshot {
            self.selection.navigate(&snapshot.results, delta);
        }
    }

    fn key(&mut self, key: KeyEvent, width: u16) -> KeyAction {
        use KeyAction::{Accept, Cancel, None, QueryChanged};

        if key.kind == KeyEventKind::Release {
            return None;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        let normal = self.mode == InputMode::Normal;
        let pending_g = std::mem::take(&mut self.pending_g);
        let page = self.page as isize;
        let half_page = (page / 2).max(1);
        let changed = match key.code {
            KeyCode::Esc if key.kind == KeyEventKind::Repeat => return None,
            KeyCode::Esc if normal => return Cancel,
            KeyCode::Esc => {
                self.mode = InputMode::Normal;
                false
            }
            KeyCode::Char('c') if control => return Cancel,
            KeyCode::Enter => return Accept,
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                if let Some(pane) = &mut self.pane {
                    pane.scroll_by(-SCROLL_STEP);
                }
                false
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                if let Some(pane) = &mut self.pane {
                    pane.scroll_by(SCROLL_STEP);
                }
                false
            }
            KeyCode::Char('o') if control => {
                if let Some(pane) = &mut self.pane {
                    pane.toggle(width);
                }
                false
            }
            KeyCode::Up => {
                self.navigate(-1);
                false
            }
            KeyCode::Down => {
                self.navigate(1);
                false
            }
            KeyCode::Char('p') if control => {
                self.navigate(-1);
                false
            }
            KeyCode::Char('n') if control => {
                self.navigate(1);
                false
            }
            KeyCode::PageUp => {
                self.navigate(-page);
                false
            }
            KeyCode::PageDown => {
                self.navigate(page);
                false
            }
            KeyCode::Tab => {
                self.toggle_mark(1);
                false
            }
            KeyCode::BackTab => {
                self.toggle_mark(-1);
                false
            }
            _ if normal => {
                match key.code {
                    KeyCode::Char('j') if plain => self.navigate(1),
                    KeyCode::Char('k') if plain => self.navigate(-1),
                    KeyCode::Char('g') if plain => {
                        if key.kind == KeyEventKind::Repeat {
                            self.pending_g = pending_g;
                        } else if pending_g {
                            self.navigate(isize::MIN);
                        } else {
                            self.pending_g = true;
                        }
                    }
                    KeyCode::Char('G') if plain => self.navigate(isize::MAX),
                    KeyCode::Char('f') if control => self.navigate(page),
                    KeyCode::Char('b') if control => self.navigate(-page),
                    KeyCode::Char('d') if control => self.navigate(half_page),
                    KeyCode::Char('u') if control => self.navigate(-half_page),
                    KeyCode::Char('i' | 'a') if plain => self.mode = InputMode::Insert,
                    KeyCode::Char('q') if plain => return Cancel,
                    _ => {}
                }
                false
            }
            KeyCode::Left => {
                self.query.left();
                false
            }
            KeyCode::Right => {
                self.query.right();
                false
            }
            KeyCode::Home => {
                self.query.cursor = 0;
                false
            }
            KeyCode::End => {
                self.query.cursor = self.query.text.len();
                false
            }
            KeyCode::Char('a') if control => {
                self.query.cursor = 0;
                false
            }
            KeyCode::Char('e') if control => {
                self.query.cursor = self.query.text.len();
                false
            }
            KeyCode::Backspace => self.query.backspace(),
            KeyCode::Delete => self.query.delete(),
            KeyCode::Char('u') if control => {
                let changed = self.query.cursor != 0;
                self.query.text.drain(..self.query.cursor);
                self.query.cursor = 0;
                changed
            }
            KeyCode::Char('w') if control => self.query.delete_word(),
            KeyCode::Char(c) if !control && !c.is_control() => {
                self.query.insert(c.encode_utf8(&mut [0; 4]));
                true
            }
            _ => false,
        };
        if changed { QueryChanged } else { None }
    }

    fn paste(&mut self, value: &str) -> bool {
        self.pending_g = false;
        if self.mode == InputMode::Normal {
            return false;
        }
        let value: String = value.chars().filter(|c| !c.is_control()).collect();
        self.query.insert(&value);
        !value.is_empty()
    }

    fn toggle_mark(&mut self, delta: isize) {
        if !self.multi {
            return;
        }
        if let Some(snapshot) = &self.snapshot
            && let Some(item) = self.selection.index.and_then(|i| snapshot.results.get(i))
        {
            if let Some(index) = self.marked.iter().position(|c| c.id == item.candidate.id) {
                self.marked.remove(index);
            } else {
                self.marked.push(item.candidate.clone());
            }
            self.selection.navigate(&snapshot.results, delta);
        }
    }

    fn accept(&mut self) -> Option<Vec<Arc<Candidate>>> {
        if !self.marked.is_empty() {
            return Some(std::mem::take(&mut self.marked));
        }
        let item = self.snapshot.as_ref()?.results.get(self.selection.index?)?;
        Some(vec![item.candidate.clone()])
    }

    fn outcome(self, accepted: Option<Vec<Arc<Candidate>>>) -> Outcome {
        let selected = if accepted.is_none()
            && self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.discovering || snapshot.matching)
            && self.selection.resume.is_some()
        {
            self.selection.resume
        } else {
            self.snapshot.as_ref().and_then(|snapshot| {
                let candidate = &snapshot.results.get(self.selection.index?)?.candidate;
                resume_selection(candidate)
            })
        };
        Outcome {
            query: self.query.text,
            selected,
            preview: self.pane.as_ref().map_or(Some(false), Pane::preference),
            accepted,
            savable: self
                .snapshot
                .as_ref()
                .is_none_or(|snapshot| snapshot.error.is_none()),
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        let [query_area, result_area, status_area] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        let mode = match self.mode {
            InputMode::Insert => "INSERT",
            InputMode::Normal => "NORMAL",
        };
        let theme = &self.theme;
        let mode_style = match self.mode {
            InputMode::Insert => theme.mode_insert,
            InputMode::Normal => theme.mode_normal,
        };
        let title = Line::from(vec![
            Span::styled(
                format!(" {} ", display(self.prompt.as_deref().unwrap_or("Query"))),
                theme.title,
            ),
            Span::styled(format!("[{mode}] "), mode_style),
        ]);
        let query_block = Block::default()
            .borders(Borders::ALL)
            .border_style(theme.border)
            .title(title);
        let query_inner = query_block.inner(query_area);
        frame.render_widget(query_block, query_area);
        if query_inner.width != 0 && query_inner.height != 0 {
            let (text, column) = self.query.viewport(query_inner.width);
            frame.render_widget(
                Paragraph::new(display(text)).style(theme.query),
                query_inner,
            );
            if self.mode == InputMode::Insert {
                frame.set_cursor_position((query_inner.x + column, query_inner.y));
            }
        }

        let width = frame.area().width;
        let preview_visible = self.pane.as_ref().is_some_and(|pane| pane.visible(width));
        let (list_area, preview_area) = if preview_visible {
            let [list, preview] =
                Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .areas(result_area);
            (list, Some(preview))
        } else {
            (result_area, None)
        };
        let result_block = Block::default()
            .borders(Borders::ALL)
            .border_style(theme.border)
            .title(Span::styled(" Results ", theme.title));
        let inner = result_block.inner(list_area);
        frame.render_widget(result_block, list_area);
        self.page = usize::from(inner.height).max(1);
        if let Some(snapshot) = &self.snapshot {
            let selected_match = if let Some(index) = self.selection.index {
                if index < self.offset {
                    self.offset = index;
                } else if index - self.offset >= self.page {
                    self.offset = index + 1 - self.page;
                }
                theme.selected_match()
            } else {
                theme.matched
            };
            self.offset = self
                .offset
                .min(snapshot.results.len().saturating_sub(self.page));
            let labels = [theme.label_accent, theme.label_muted];
            let selected_labels = labels.map(|style| theme.selected_label(style));
            let items = snapshot
                .results
                .iter()
                .enumerate()
                .skip(self.offset)
                .take(self.page)
                .map(|(index, item)| {
                    let selected = self.selection.index == Some(index);
                    let marked = self.marked.iter().any(|c| c.id == item.candidate.id);
                    let mut spans = vec![if selected {
                        Span::styled("> ", theme.cursor)
                    } else {
                        Span::raw("  ")
                    }];
                    if self.multi {
                        spans.push(if marked {
                            Span::styled("[x] ", theme.marked)
                        } else {
                            Span::styled("[ ] ", theme.unmarked)
                        });
                    }
                    let matched = if selected {
                        selected_match
                    } else {
                        theme.matched
                    };
                    let labels = if selected { selected_labels } else { labels };
                    match_spans(&mut spans, item, matched, labels);
                    let style = if selected { theme.selected } else { theme.item };
                    ListItem::new(Line::from(spans)).style(style)
                });
            frame.render_widget(List::new(items), inner);
        }
        if let (Some(pane), Some(area)) = (self.pane.as_mut(), preview_area) {
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(theme.border)
                .title(Span::styled(" Preview ", theme.title));
            let inner = block.inner(area);
            frame.render_widget(block, area);
            if inner.width != 0 && inner.height != 0 {
                let rows = pane.rows(usize::from(inner.width), usize::from(inner.height));
                frame.render_widget(Paragraph::new(rows), inner);
            }
        }

        let status = if let Some(snapshot) = &self.snapshot {
            let state = if snapshot.discovering && snapshot.matching {
                " · discovering/matching"
            } else if snapshot.discovering {
                " · discovering"
            } else if snapshot.matching {
                " · matching"
            } else {
                ""
            };
            let diagnostic = snapshot
                .error
                .as_deref()
                .or(snapshot.warning.as_deref())
                .map_or(Cow::Borrowed(""), |message| {
                    Cow::Owned(format!(" · {}", display(message)))
                });
            format!(
                "{} / {}{}{}",
                snapshot.matched, snapshot.candidates, state, diagnostic
            )
        } else {
            "Matching…".to_owned()
        };
        let marks = if self.multi {
            format!(" · {} marked (Tab)", self.marked.len())
        } else {
            String::new()
        };
        let preview = if self.pane.is_some() {
            " · Ctrl-O preview"
        } else {
            ""
        };
        let mode_help = match self.mode {
            InputMode::Insert => "Esc normal",
            InputMode::Normal => "i/a insert · Esc/q cancel",
        };
        frame.render_widget(
            Paragraph::new(format!(
                "{status}{marks} · Enter accept{preview} · {mode_help}"
            ))
            .style(
                if self.snapshot.as_ref().is_some_and(|s| s.error.is_some()) {
                    theme.error
                } else {
                    theme.status
                },
            ),
            status_area,
        );
    }
}

// Candidate values stay byte-exact; control characters belong in the display as glyphs, not controls.
fn display(text: &str) -> Cow<'_, str> {
    if !text.chars().any(char::is_control) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .map(|c| match c {
                '\n' => '⏎',
                '\r' => '␍',
                '\t' => '⇥',
                c if c.is_control() => '�',
                c => c,
            })
            .collect(),
    )
}

fn match_spans<'a>(
    spans: &mut Vec<Span<'a>>,
    item: &'a SearchMatch,
    matched: Style,
    [accent, muted]: [Style; 2],
) {
    let text = item.display_text();
    let mut labels = item
        .display_styles()
        .iter()
        .filter(|label| match label.style {
            LabelStyle::Accent => accent != Style::default(),
            LabelStyle::Muted => muted != Style::default(),
        })
        .peekable();
    let mut push_unmatched = |spans: &mut Vec<Span<'a>>, mut offset: usize, end: usize| {
        while offset < end
            && let Some(label) = labels.peek()
        {
            if label.end <= offset {
                labels.next();
                continue;
            }
            if label.start >= end {
                break;
            }
            if offset < label.start {
                spans.push(Span::raw(display(&text[offset..label.start])));
            }
            let style = match label.style {
                LabelStyle::Accent => accent,
                LabelStyle::Muted => muted,
            };
            let stop = end.min(label.end);
            spans.push(Span::styled(
                display(&text[offset.max(label.start)..stop]),
                style,
            ));
            offset = stop;
        }
        if offset < end {
            spans.push(Span::raw(display(&text[offset..end])));
        }
    };

    let mut offset = 0;
    for &(start, end) in &item.ranges {
        if start < offset
            || start >= end
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        push_unmatched(spans, offset, start);
        spans.push(Span::styled(display(&text[start..end]), matched));
        offset = end;
    }
    push_unmatched(spans, offset, text.len());
}

/// Run a picker on a terminal using an existing search session.
/// Call from outside an async worker or on a blocking thread with a Tokio runtime.
pub fn run(
    search: &impl Search,
    mut history: Option<HistoryReceiver>,
    mut options: Options,
) -> Result<Outcome> {
    // Under NO_COLOR, Crossterm's empty color parameters reset attributes
    // mid-frame. Omit color changes before they reach the backend instead.
    if Colored::ansi_color_disabled_memoized() {
        options.theme.clear_colors();
    }
    let _guard = TerminalGuard::enter()?;
    // stderr is unbuffered; batch Ratatui's per-cell writes until the frame is flushed.
    let output = BufWriter::with_capacity(64 * 1024, io::stderr());
    let mut terminal = Terminal::new(CrosstermBackend::new(output))?;
    let mut snapshots = search.subscribe();
    let pane = (options.previewable || options.preview_provider.is_some()).then(|| {
        let mut pane = Pane::new(Handle::current(), options.preview);
        pane.provider = options.preview_provider;
        pane.file_targets_only = options.preview_file_targets_only;
        pane.theme = options.theme.clone();
        pane
    });
    let mut finder = Finder::new(
        snapshots.borrow_and_update().clone(),
        options.multi,
        pane,
        options.selected,
        options.initial_mode,
    );
    finder.prompt = options.prompt;
    finder.theme = options.theme;
    let mut redraw = true;
    loop {
        if let Some(receiver) = history.as_mut() {
            match receiver.try_recv() {
                Ok(result) => {
                    search.set_history(result?);
                    history = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Closed) => anyhow::bail!("history load ended unexpectedly"),
            }
        }
        if snapshots
            .has_changed()
            .context("search ended unexpectedly")?
        {
            redraw |= finder.update(snapshots.borrow_and_update().clone());
        }
        let width = terminal.size().context("reading terminal size")?.width;
        redraw |= finder.sync_preview(width, Instant::now());
        if redraw {
            terminal.draw(|frame| finder.draw(frame))?;
            redraw = false;
        }
        // Poll in short intervals so a slow provider never blocks editing or navigation.
        if !event::poll(Duration::from_millis(16)).context("polling terminal input")? {
            continue;
        }
        let changed = match event::read().context("reading terminal input")? {
            Event::Resize(_, _) => false,
            Event::Paste(value) => finder.paste(&value),
            Event::Key(key) if key.kind != KeyEventKind::Release => match finder.key(key, width) {
                KeyAction::Cancel => return Ok(finder.outcome(None)),
                KeyAction::Accept => {
                    if let Some(values) = finder.accept() {
                        return Ok(finder.outcome(Some(values)));
                    }
                    false
                }
                KeyAction::QueryChanged => true,
                KeyAction::None => false,
            },
            _ => continue,
        };
        if changed {
            finder.set_query(search);
        }
        redraw = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_candidate_iterator_does_not_hold_runtime_open() {
        let (source, items) = std::sync::mpsc::channel::<kiri_core::CandidateInput>();
        let (started, reading) = std::sync::mpsc::channel();
        let (finished, shutdown) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let (search, input) = kiri_core::Session::start(Default::default());
                let mut items = items.into_iter();
                spawn_candidates(
                    std::iter::from_fn(move || {
                        started.send(()).unwrap();
                        items.next()
                    }),
                    input,
                )
                .unwrap();
                reading.recv_timeout(Duration::from_secs(5)).unwrap();
                drop(search);
            });
            drop(runtime);
            finished.send(()).unwrap();
        });
        let result = shutdown.recv_timeout(Duration::from_secs(5));
        drop(source);
        worker.join().unwrap();
        result.expect("runtime must shut down before the candidate source closes");
    }

    fn result(id: u64) -> SearchMatch {
        SearchMatch {
            candidate: Arc::new(Candidate {
                id,
                text: id.to_string(),
                value: id.to_string().into_bytes(),
                file_target: false,
                size: None,
                modified: None,
                location: None,
            }),
            label: None,
            label_styles: None,
            score: 0,
            kind: kiri_core::MatchKind::All,
            ranges: Vec::new(),
        }
    }

    #[test]
    fn selection_follows_the_terminal_palette_with_or_without_color() {
        use ratatui::{
            backend::TestBackend,
            style::{Color, Modifier},
        };

        for no_color in [false, true] {
            let mut finder = Finder::new(
                Arc::new(Snapshot {
                    revision: 0,
                    history_revision: 0,
                    query: String::new(),
                    discovering: false,
                    matching: false,
                    candidates: 2,
                    matched: 2,
                    results: vec![result(1), result(2)],
                    error: None,
                    warning: None,
                }),
                false,
                None,
                None,
                InputMode::Insert,
            );
            if no_color {
                finder.theme.clear_colors();
            }
            let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
            for selected_y in [4, 5] {
                terminal.draw(|frame| finder.draw(frame)).unwrap();
                let buffer = terminal.backend().buffer();
                for (y, text) in [(4, "1"), (5, "2")] {
                    let body = &buffer[(3, y)];
                    assert_eq!(body.symbol(), text);
                    assert_eq!((body.fg, body.bg), (Color::Reset, Color::Reset));
                    for x in 1..19 {
                        assert_eq!(
                            buffer[(x, y)].modifier.contains(Modifier::REVERSED),
                            y == selected_y
                        );
                    }
                }
                if no_color {
                    assert!(buffer.content().iter().all(|cell| {
                        (cell.fg, cell.bg, cell.underline_color)
                            == (Color::Reset, Color::Reset, Color::Reset)
                    }));
                } else {
                    assert_eq!(buffer[(1, selected_y)].fg, Color::Magenta);
                }
                key(&mut finder, KeyCode::Down, KeyModifiers::NONE);
            }
        }
    }

    #[test]
    fn label_styles_yield_to_matches_and_keep_selected_rows_legible() {
        use kiri_core::LabelSpan;
        use ratatui::{
            backend::TestBackend,
            style::{Color, Modifier},
        };

        let styled_result = |id| {
            let mut hit = result(id);
            hit.label = Some(Arc::new("éab\tc".into()));
            hit.label_styles = Some(Arc::new(vec![
                LabelSpan {
                    start: 0,
                    end: 3,
                    style: LabelStyle::Accent,
                },
                LabelSpan {
                    start: 3,
                    end: 6,
                    style: LabelStyle::Muted,
                },
            ]));
            hit.ranges = vec![(2, 4)];
            hit
        };
        let mut finder = Finder::new(
            Arc::new(Snapshot {
                revision: 0,
                history_revision: 0,
                query: "ab".into(),
                discovering: false,
                matching: false,
                candidates: 2,
                matched: 2,
                results: vec![styled_result(1), styled_result(2)],
                error: None,
                warning: None,
            }),
            false,
            None,
            None,
            InputMode::Insert,
        );
        let HexColor(r, g, b) = HexColor(0x31, 0x32, 0x44);
        finder.theme = ThemeConfig {
            preset: Some(ThemePreset::CatppuccinMocha),
            muted: Some(HexColor(r, g, b)),
            ..Default::default()
        }
        .theme()
        .unwrap();
        let accent = Color::Rgb(0x89, 0xb4, 0xfa);
        let matched = Color::Rgb(0xf9, 0xe2, 0xaf);
        let surface = Color::Rgb(r, g, b);
        let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
        terminal.draw(|frame| finder.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        for y in [4, 5] {
            let selected = y == 4;
            let secondary = if selected {
                Color::Rgb(255, 255, 255)
            } else {
                surface
            };
            for (offset, (symbol, foreground)) in [
                ("é", accent),
                ("a", matched),
                ("b", matched),
                ("⇥", secondary),
                ("c", secondary),
            ]
            .into_iter()
            .enumerate()
            {
                let cell = &buffer[(3 + offset as u16, y)];
                assert_eq!(cell.symbol(), symbol);
                assert_eq!(cell.fg, foreground);
                assert_eq!(cell.bg, if selected { surface } else { Color::Reset });
            }
        }

        finder.theme.clear_colors();
        terminal.draw(|frame| finder.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        for y in [4, 5] {
            for x in 3..8 {
                let cell = &buffer[(x, y)];
                assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
                assert_eq!(cell.modifier.contains(Modifier::REVERSED), y == 4);
                assert_eq!(
                    cell.modifier.contains(Modifier::BOLD),
                    y == 4 || x == 4 || x == 5
                );
            }
        }
    }

    #[test]
    fn keeps_explicit_selection_when_progressive_results_reorder() {
        let mut selection = Selection::default();
        selection.refresh(&[result(1), result(2)]);
        selection.refresh(&[result(3), result(1), result(2)]);
        assert_eq!(selection.index, Some(0));
        selection.navigate(&[result(3), result(1), result(2)], 1);
        selection.refresh(&[result(4), result(2), result(3), result(1)]);
        assert_eq!(selection.index, Some(3));
        selection.refresh(&[result(2)]);
        selection.refresh(&[result(1), result(2)]);
        assert_eq!(selection.index, Some(0));
    }

    #[test]
    fn restores_hit_only_when_path_line_and_column_match() {
        let hit = |id, line, column| {
            let mut result = result(id);
            let candidate = Arc::get_mut(&mut result.candidate).unwrap();
            candidate.value = b"file.rs".to_vec();
            candidate.location = Some(kiri_core::Location { line, column });
            result
        };
        let mut selection = Selection {
            resume: resume_selection(&hit(4, 7, 2).candidate),
            ..Default::default()
        };
        selection.refresh(&[result(4), hit(8, 7, 3)]);
        assert_eq!(selection.index, Some(0));
        selection.refresh(&[hit(7, 6, 2), hit(8, 7, 3), hit(9, 7, 2)]);
        assert_eq!(selection.index, Some(2));
        selection.refresh(&[hit(9, 7, 2), hit(8, 7, 3)]);
        assert_eq!(selection.index, Some(0));
        selection.refresh(&[hit(8, 7, 3)]);
        selection.refresh(&[hit(8, 7, 3), hit(9, 7, 2)]);
        assert_eq!(selection.index, Some(1));
        // Manual navigation supersedes the saved identity.
        selection.navigate(&[hit(8, 7, 3), hit(9, 7, 2)], -1);
        selection.refresh(&[hit(9, 7, 2), hit(8, 7, 3)]);
        assert_eq!(selection.index, Some(1));
    }

    #[test]
    fn cancellation_keeps_pending_resume_selection_until_search_settles() {
        let saved = resume_selection(&result(2).candidate);
        let snapshot = |discovering| {
            Arc::new(Snapshot {
                revision: 0,
                history_revision: 0,
                query: String::new(),
                discovering,
                matching: false,
                candidates: 1,
                matched: 1,
                results: vec![result(1)],
                error: None,
                warning: None,
            })
        };
        let finder = Finder::new(
            snapshot(true),
            false,
            None,
            saved.clone(),
            InputMode::Insert,
        );
        assert_eq!(finder.outcome(None).selected, saved);

        let mut finder = Finder::new(
            snapshot(true),
            false,
            None,
            saved.clone(),
            InputMode::Insert,
        );
        let accepted = finder.accept();
        let fallback = resume_selection(&result(1).candidate);
        assert_eq!(finder.outcome(accepted).selected, fallback);

        let finder = Finder::new(snapshot(false), false, None, saved, InputMode::Insert);
        assert_eq!(finder.outcome(None).selected, fallback);
    }

    #[tokio::test]
    async fn label_render_error_is_visible_without_preventing_resume() {
        let (session, input) = kiri_core::Session::start_with_display(
            kiri_core::SessionOptions {
                query: "original".into(),
                ..Default::default()
            },
            |_| Err("cannot format label".into()),
        );
        let mut snapshots = session.subscribe();
        input
            .send(kiri_core::ProviderEvent::Candidate(
                kiri_core::CandidateInput::new("original label", b"path.txt".to_vec()),
            ))
            .await
            .unwrap();
        drop(input);
        let snapshot = tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|snapshot| !snapshot.discovering && !snapshot.matching),
        )
        .await
        .expect("search did not settle")
        .unwrap()
        .clone();
        let mut finder = Finder::new(snapshot, false, None, None, InputMode::Insert);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(64, 8)).unwrap();
        terminal.draw(|frame| finder.draw(frame)).unwrap();
        let row = |y| {
            let buffer = terminal.backend().buffer();
            (0..64).map(|x| buffer[(x, y)].symbol()).collect::<String>()
        };
        assert!(row(4).contains("original label"));
        assert!(row(7).contains("cannot format label"));

        let outcome = finder.outcome(None);
        assert!(outcome.savable);
        assert_eq!(outcome.query, "original");
        assert_eq!(outcome.selected.unwrap().value, "path.txt");
    }

    #[tokio::test]
    async fn does_not_save_selection_from_the_previous_query() {
        let (session, _input) = kiri_core::Session::start(kiri_core::SessionOptions::default());
        let snapshot = Arc::new(Snapshot {
            revision: 0,
            history_revision: 0,
            query: String::new(),
            discovering: true,
            matching: false,
            candidates: 1,
            matched: 1,
            results: vec![result(1)],
            error: None,
            warning: None,
        });
        let mut finder = Finder::new(
            snapshot.clone(),
            false,
            None,
            resume_selection(&snapshot.results[0].candidate),
            InputMode::Insert,
        );
        finder.query.insert("new");
        finder.set_query(&session);
        assert!(!finder.update(snapshot));
        let outcome = finder.outcome(None);
        assert_eq!(outcome.query, "new");
        assert!(outcome.selected.is_none());
    }

    fn modal_finder(mode: InputMode) -> Finder {
        Finder::new(
            Arc::new(Snapshot {
                revision: 0,
                history_revision: 0,
                query: "日".into(),
                discovering: false,
                matching: false,
                candidates: 10,
                matched: 10,
                results: (1..=10).map(result).collect(),
                error: None,
                warning: None,
            }),
            true,
            None,
            None,
            mode,
        )
    }

    fn key(finder: &mut Finder, code: KeyCode, modifiers: KeyModifiers) -> KeyAction {
        finder.key(KeyEvent::new(code, modifiers), 120)
    }

    #[test]
    fn modal_keys_navigate_without_changing_the_query() {
        let mut finder = modal_finder(InputMode::Normal);
        let plain = KeyModifiers::NONE;
        finder.page = 4;
        for (c, index) in [('j', 1), ('k', 0), ('G', 9), ('g', 9), ('g', 0)] {
            assert_eq!(key(&mut finder, KeyCode::Char(c), plain), KeyAction::None);
            assert_eq!(finder.selection.index, Some(index));
        }
        for (c, index) in [('f', 4), ('d', 6), ('u', 4), ('b', 0)] {
            key(&mut finder, KeyCode::Char(c), KeyModifiers::CONTROL);
            assert_eq!(finder.selection.index, Some(index));
        }
        for c in ['G', 'g', 'k', 'g'] {
            key(&mut finder, KeyCode::Char(c), plain);
        }
        assert_eq!(finder.selection.index, Some(8));
        key(&mut finder, KeyCode::Tab, plain);
        assert_eq!(finder.selection.index, Some(9));
        assert_eq!(key(&mut finder, KeyCode::Enter, plain), KeyAction::Accept);
        assert_eq!(finder.accept().unwrap()[0].id, 9);
        assert!(!finder.paste("ignored"));
        assert_eq!(finder.query.text, "日");
    }

    #[test]
    fn escape_switches_mode_and_insert_restores_query_editing() {
        let mut finder = modal_finder(InputMode::Insert);
        let plain = KeyModifiers::NONE;
        assert_eq!(
            key(&mut finder, KeyCode::Char('j'), plain),
            KeyAction::QueryChanged
        );
        assert_eq!(key(&mut finder, KeyCode::Esc, plain), KeyAction::None);
        assert_eq!(finder.mode, InputMode::Normal);
        assert_eq!(
            finder.key(
                KeyEvent::new_with_kind(KeyCode::Esc, plain, KeyEventKind::Repeat),
                120
            ),
            KeyAction::None
        );
        assert_eq!(key(&mut finder, KeyCode::Esc, plain), KeyAction::Cancel);
        assert_eq!(
            key(&mut finder, KeyCode::Char('q'), plain),
            KeyAction::Cancel
        );
        for c in ['i', 'a'] {
            key(&mut finder, KeyCode::Char(c), plain);
            assert_eq!(finder.mode, InputMode::Insert);
            assert_eq!(
                key(&mut finder, KeyCode::Char('q'), plain),
                KeyAction::QueryChanged
            );
            assert!(finder.paste("本\n"));
            key(&mut finder, KeyCode::Esc, plain);
        }
        assert_eq!(finder.query.text, "日jq本q本");
        assert_eq!(
            key(&mut finder, KeyCode::Char('c'), KeyModifiers::CONTROL),
            KeyAction::Cancel
        );
    }

    #[test]
    fn edits_at_utf8_boundaries_and_scrolls_in_cells() {
        let mut query = Query::new("a日b".into());
        query.left();
        assert_eq!(query.viewport(3), ("日b", 2));
        assert!(query.backspace());
        query.insert("é");
        assert_eq!(query.text, "aéb");
        assert!(query.delete());
        assert_eq!(query.text, "aé");
        query.left();
        assert!(query.backspace());
        assert_eq!(query.text, "é");
    }

    fn drawn(theme: Theme, query: &str) -> ratatui::buffer::Buffer {
        let mut hit = result(1);
        hit.candidate = Arc::new(Candidate {
            text: "alpha".into(),
            ..Arc::try_unwrap(hit.candidate).unwrap()
        });
        hit.ranges = vec![(0, query.len())];
        let snapshot = Arc::new(Snapshot {
            revision: 0,
            history_revision: 0,
            query: query.into(),
            discovering: false,
            matching: false,
            candidates: 1,
            matched: 1,
            results: vec![hit],
            error: Some("permission denied".into()),
            warning: None,
        });
        let mut finder = Finder::new(snapshot, false, None, None, InputMode::Insert);
        finder.theme = theme;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(64, 8)).unwrap();
        terminal.draw(|frame| finder.draw(frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn cell_of<'a>(buffer: &'a ratatui::buffer::Buffer, symbol: &str) -> &'a ratatui::buffer::Cell {
        buffer
            .content()
            .iter()
            .find(|cell| cell.symbol() == symbol)
            .unwrap_or_else(|| panic!("{symbol:?} not drawn"))
    }

    #[test]
    fn palette_selection_contrasts_with_its_effective_surface() {
        use ratatui::style::Color;
        for (preset, surface, foreground, background) in [
            (
                ThemePreset::CatppuccinLatte,
                None,
                Color::Rgb(0, 0, 0),
                Color::Rgb(0xcc, 0xd0, 0xda),
            ),
            (
                ThemePreset::CatppuccinMocha,
                None,
                Color::Rgb(255, 255, 255),
                Color::Rgb(0x31, 0x32, 0x44),
            ),
            (
                ThemePreset::CatppuccinLatte,
                Some(HexColor(0, 0, 255)),
                Color::Rgb(255, 255, 255),
                Color::Rgb(0, 0, 255),
            ),
            (
                ThemePreset::CatppuccinMocha,
                Some(HexColor(0, 255, 0)),
                Color::Rgb(0, 0, 0),
                Color::Rgb(0, 255, 0),
            ),
        ] {
            let theme = ThemeConfig {
                preset: Some(preset),
                surface,
                ..ThemeConfig::default()
            }
            .theme()
            .unwrap();
            let buffer = drawn(theme, "al");
            let selected = &buffer[(5, 4)];
            assert_eq!(selected.symbol(), "p");
            assert_eq!((selected.fg, selected.bg), (foreground, background));
        }
    }

    #[test]
    fn palette_full_match_remains_visible_on_selection() {
        use ratatui::style::{Color, Modifier};

        for (preset, surface, foreground, background, underlined) in [
            (
                ThemePreset::CatppuccinLatte,
                None,
                Color::Rgb(0, 0, 0),
                Color::Rgb(0xcc, 0xd0, 0xda),
                true,
            ),
            (
                ThemePreset::CatppuccinLatte,
                Some(HexColor(0xdf, 0x8e, 0x1d)),
                Color::Rgb(0, 0, 0),
                Color::Rgb(0xdf, 0x8e, 0x1d),
                true,
            ),
            (
                ThemePreset::CatppuccinMocha,
                None,
                Color::Rgb(0xf9, 0xe2, 0xaf),
                Color::Rgb(0x31, 0x32, 0x44),
                false,
            ),
        ] {
            let theme = ThemeConfig {
                preset: Some(preset),
                surface,
                ..ThemeConfig::default()
            }
            .theme()
            .unwrap();
            let buffer = drawn(theme, "alpha");
            for (x, symbol) in ["a", "l", "p", "h", "a"].into_iter().enumerate() {
                let cell = &buffer[(3 + x as u16, 4)];
                assert_eq!(cell.symbol(), symbol);
                assert_eq!((cell.fg, cell.bg), (foreground, background), "{preset:?}");
                assert_eq!(cell.modifier.contains(Modifier::UNDERLINED), underlined);
            }
        }
    }

    #[test]
    fn default_theme_colors_accents_without_overriding_status_or_border() {
        use ratatui::style::Color;
        let colored = drawn(Theme::default(), "al");
        assert_eq!(cell_of(&colored, "I").fg, Color::Green, "mode tag");
        assert_eq!(cell_of(&colored, "Q").fg, Color::Cyan, "prompt title");
        assert_eq!(cell_of(&colored, "┌").fg, Color::Reset, "border");
        assert_eq!(colored[(1, 4)].fg, Color::Magenta, "cursor");
        assert_eq!(colored[(3, 4)].fg, Color::Yellow, "matched text");
        assert_eq!(colored[(5, 4)].fg, Color::Reset, "unmatched text");
        let status = "1 / 1 · permission denied · Enter accept · Esc normal";
        for (x, character) in status.chars().enumerate() {
            let cell = &colored[(x as u16, 7)];
            assert_eq!(cell.symbol(), character.encode_utf8(&mut [0; 4]));
            assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
        }

        let plain = drawn(Theme::plain(), "al");
        assert_eq!(cell_of(&plain, "I").fg, Color::Reset);
        assert_eq!(cell_of(&plain, "┌").fg, Color::Reset);
        assert_eq!(plain[(3, 4)].fg, Color::Yellow, "match highlight is kept");
    }
}
