mod preview;

use std::{
    borrow::Cow,
    io::{self, IsTerminal},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{
        Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
        enable_raw_mode,
    },
};
use kiri_core::{Candidate, SearchMatch, Snapshot};
use kiri_protocol::ResumeSelection;
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
};
use tokio::{runtime::Handle, sync::oneshot::error::TryRecvError};
use unicode_width::UnicodeWidthChar;

use crate::{HistoryReceiver, Search};
use preview::{Pane, SCROLL_STEP};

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

pub(crate) struct Outcome {
    pub query: String,
    pub selected: Option<ResumeSelection>,
    pub preview: Option<bool>,
    pub accepted: Option<Vec<Arc<Candidate>>>,
    pub savable: bool,
}

struct Finder {
    query: Query,
    revision: u64,
    snapshot: Option<Arc<Snapshot>>,
    selection: Selection,
    marked: Vec<Arc<Candidate>>,
    multi: bool,
    offset: usize,
    page: usize,
    /// Present when candidates can be previewed (files and grep hits).
    pane: Option<Pane>,
}

impl Finder {
    fn new(
        snapshot: Arc<Snapshot>,
        multi: bool,
        pane: Option<Pane>,
        resume: Option<ResumeSelection>,
    ) -> Self {
        let mut selection = Selection {
            resume,
            ..Default::default()
        };
        selection.refresh(&snapshot.results);
        Self {
            query: Query::new(snapshot.query.clone()),
            revision: snapshot.revision,
            snapshot: Some(snapshot),
            selection,
            marked: Vec::new(),
            multi,
            offset: 0,
            page: 1,
            pane,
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

        let query_block = Block::default().borders(Borders::ALL).title(" Query ");
        let query_inner = query_block.inner(query_area);
        frame.render_widget(query_block, query_area);
        if query_inner.width != 0 && query_inner.height != 0 {
            let (text, column) = self.query.viewport(query_inner.width);
            frame.render_widget(Paragraph::new(display(text)), query_inner);
            frame.set_cursor_position((query_inner.x + column, query_inner.y));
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
        let result_block = Block::default().borders(Borders::ALL).title(" Results ");
        let inner = result_block.inner(list_area);
        frame.render_widget(result_block, list_area);
        self.page = usize::from(inner.height).max(1);
        if let Some(snapshot) = &self.snapshot {
            if let Some(index) = self.selection.index {
                if index < self.offset {
                    self.offset = index;
                } else if index - self.offset >= self.page {
                    self.offset = index + 1 - self.page;
                }
            }
            self.offset = self
                .offset
                .min(snapshot.results.len().saturating_sub(self.page));
            let items = snapshot
                .results
                .iter()
                .enumerate()
                .skip(self.offset)
                .take(self.page)
                .map(|(index, item)| {
                    let selected = self.selection.index == Some(index);
                    let marked = self.marked.iter().any(|c| c.id == item.candidate.id);
                    let mut spans = vec![Span::raw(if selected { "> " } else { "  " })];
                    if self.multi {
                        spans.push(Span::raw(if marked { "[x] " } else { "[ ] " }));
                    }
                    match_spans(&mut spans, item);
                    let style = if selected {
                        Style::default().add_modifier(Modifier::REVERSED)
                    } else {
                        Style::default()
                    };
                    ListItem::new(Line::from(spans)).style(style)
                });
            frame.render_widget(List::new(items), inner);
        }
        if let (Some(pane), Some(area)) = (self.pane.as_mut(), preview_area) {
            let block = Block::default().borders(Borders::ALL).title(" Preview ");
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
            let error = snapshot.error.as_ref().map_or(Cow::Borrowed(""), |error| {
                Cow::Owned(format!(" · {}", display(error)))
            });
            format!(
                "{} / {}{}{}",
                snapshot.matched, snapshot.candidates, state, error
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
        frame.render_widget(
            Paragraph::new(format!(
                "{status}{marks} · Enter accept{preview} · Esc cancel"
            )),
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

fn match_spans<'a>(spans: &mut Vec<Span<'a>>, item: &'a SearchMatch) {
    let text = &item.candidate.text;
    let mut offset = 0;
    for &(start, end) in &item.ranges {
        if start < offset
            || start >= end
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        spans.push(Span::raw(display(&text[offset..start])));
        spans.push(Span::styled(
            display(&text[start..end]),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        offset = end;
    }
    spans.push(Span::raw(display(&text[offset..])));
}

pub(crate) fn run(
    search: &impl Search,
    mut history: Option<HistoryReceiver>,
    multi: bool,
    previewable: bool,
    preview: Option<bool>,
    selected: Option<ResumeSelection>,
) -> Result<Outcome> {
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stderr()))?;
    let mut snapshots = search.subscribe();
    let pane = previewable.then(|| Pane::new(Handle::current(), preview));
    let mut finder = Finder::new(snapshots.borrow_and_update().clone(), multi, pane, selected);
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
        let mut changed = false;
        match event::read().context("reading terminal input")? {
            Event::Resize(_, _) => {}
            Event::Paste(value) => {
                let value: String = value.chars().filter(|c| !c.is_control()).collect();
                changed = !value.is_empty();
                finder.query.insert(&value);
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    KeyCode::Esc => return Ok(finder.outcome(None)),
                    KeyCode::Char('c') if control => return Ok(finder.outcome(None)),
                    KeyCode::Enter => {
                        if let Some(values) = finder.accept() {
                            return Ok(finder.outcome(Some(values)));
                        }
                    }
                    KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                        if let Some(pane) = &mut finder.pane {
                            pane.scroll_by(-SCROLL_STEP);
                        }
                    }
                    KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                        if let Some(pane) = &mut finder.pane {
                            pane.scroll_by(SCROLL_STEP);
                        }
                    }
                    KeyCode::Char('o') if control => {
                        let width = terminal.size().context("reading terminal size")?.width;
                        if let Some(pane) = &mut finder.pane {
                            pane.toggle(width);
                        }
                    }
                    KeyCode::Up => finder.navigate(-1),
                    KeyCode::Down => finder.navigate(1),
                    KeyCode::Char('p') if control => finder.navigate(-1),
                    KeyCode::Char('n') if control => finder.navigate(1),
                    KeyCode::PageUp => finder.navigate(-(finder.page as isize)),
                    KeyCode::PageDown => finder.navigate(finder.page as isize),
                    KeyCode::Tab => finder.toggle_mark(1),
                    KeyCode::BackTab => finder.toggle_mark(-1),
                    KeyCode::Left => finder.query.left(),
                    KeyCode::Right => finder.query.right(),
                    KeyCode::Home => finder.query.cursor = 0,
                    KeyCode::End => finder.query.cursor = finder.query.text.len(),
                    KeyCode::Char('a') if control => finder.query.cursor = 0,
                    KeyCode::Char('e') if control => finder.query.cursor = finder.query.text.len(),
                    KeyCode::Backspace => changed = finder.query.backspace(),
                    KeyCode::Delete => changed = finder.query.delete(),
                    KeyCode::Char('u') if control => {
                        changed = finder.query.cursor != 0;
                        finder.query.text.drain(..finder.query.cursor);
                        finder.query.cursor = 0;
                    }
                    KeyCode::Char('w') if control => changed = finder.query.delete_word(),
                    KeyCode::Char(c) if !control && !c.is_control() => {
                        finder.query.insert(c.encode_utf8(&mut [0; 4]));
                        changed = true;
                    }
                    _ => {}
                }
            }
            _ => continue,
        }
        if changed {
            finder.set_query(search);
        }
        redraw = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(id: u64) -> SearchMatch {
        SearchMatch {
            candidate: Arc::new(Candidate {
                id,
                text: id.to_string(),
                value: id.to_string().into_bytes(),
                size: None,
                modified: None,
                location: None,
            }),
            score: 0,
            kind: kiri_core::MatchKind::All,
            ranges: Vec::new(),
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
            })
        };
        let finder = Finder::new(snapshot(true), false, None, saved.clone());
        assert_eq!(finder.outcome(None).selected, saved);

        let mut finder = Finder::new(snapshot(true), false, None, saved.clone());
        let accepted = finder.accept();
        let fallback = resume_selection(&result(1).candidate);
        assert_eq!(finder.outcome(accepted).selected, fallback);

        let finder = Finder::new(snapshot(false), false, None, saved);
        assert_eq!(finder.outcome(None).selected, fallback);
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
        });
        let mut finder = Finder::new(
            snapshot.clone(),
            false,
            None,
            resume_selection(&snapshot.results[0].candidate),
        );
        finder.query.insert("new");
        finder.set_query(&session);
        assert!(!finder.update(snapshot));
        let outcome = finder.outcome(None);
        assert_eq!(outcome.query, "new");
        assert!(outcome.selected.is_none());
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
}
