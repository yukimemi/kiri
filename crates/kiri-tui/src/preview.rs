//! The finder's preview pane: it follows the selected candidate, fetches the
//! excerpt off the UI thread and only ever shows the result for the current
//! selection and query revision.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use kiri_core::{Candidate, Preview, PreviewOptions};
use ratatui::text::{Line, Span};
use tokio::{runtime::Handle, sync::mpsc, task::AbortHandle};
use unicode_width::UnicodeWidthChar;

use super::{Theme, display};

/// Selection changes settle for this long before a file is read.
const DEBOUNCE: Duration = Duration::from_millis(40);
const TAB: &str = "    ";
/// Terminals at least this wide show the pane without being asked.
const AUTO_WIDTH: u16 = 100;
/// An explicit toggle still hides the pane below this width.
const TOGGLE_WIDTH: u16 = 60;
pub(super) const SCROLL_STEP: isize = 3;

/// Candidate id and snapshot revision the preview was requested for.
pub(super) type Key = (u64, u64);

/// What is read: grep hits focus their line, files start at the top.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    value: Vec<u8>,
    line: Option<u32>,
}

impl Target {
    fn of(candidate: &Candidate) -> Self {
        Self {
            value: candidate.value.clone(),
            line: candidate.location.map(|location| location.line),
        }
    }
}

pub(super) struct Pane {
    pub(super) provider: Option<super::PreviewProvider>,
    pub(super) file_targets_only: bool,
    pub(super) theme: Theme,
    handle: Handle,
    sender: mpsc::UnboundedSender<(Key, Preview)>,
    receiver: mpsc::UnboundedReceiver<(Key, Preview)>,
    /// `None` follows the terminal width, `Some` is the user's choice.
    enabled: Option<bool>,
    wanted: Option<(Key, Target)>,
    loaded: Option<(Target, Preview)>,
    due: Option<Instant>,
    inflight: Option<AbortHandle>,
    scroll: isize,
    height: usize,
}

impl Pane {
    pub(super) fn new(handle: Handle, enabled: Option<bool>) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        Self {
            provider: None,
            file_targets_only: false,
            theme: Theme::default(),
            handle,
            sender,
            receiver,
            enabled,
            wanted: None,
            loaded: None,
            due: None,
            inflight: None,
            scroll: 0,
            height: 0,
        }
    }

    pub(super) fn visible(&self, width: u16) -> bool {
        match self.enabled {
            None => width >= AUTO_WIDTH,
            Some(on) => on && width >= TOGGLE_WIDTH,
        }
    }

    pub(super) fn preference(&self) -> Option<bool> {
        self.enabled
    }

    pub(super) fn toggle(&mut self, width: u16) {
        self.enabled = Some(!self.enabled.unwrap_or(width >= AUTO_WIDTH));
    }

    pub(super) fn scroll_by(&mut self, delta: isize) {
        self.scroll = self.scroll.saturating_add(delta);
    }

    /// Follow the selection (`None`: nothing selected yet or pane hidden). A new key
    /// drops the running read and any other file's excerpt; the excerpt of the same
    /// file and line stays (typing in the files picker, a pending grep query), but is
    /// only shown while that candidate is selected again.
    pub(super) fn want(&mut self, next: Option<(Key, &Candidate)>, now: Instant) {
        let next = next.filter(|(_, candidate)| !self.file_targets_only || candidate.file_target);
        if self.wanted.as_ref().map(|(key, _)| *key) == next.map(|(key, _)| key) {
            return;
        }
        self.wanted = next.map(|(key, candidate)| (key, Target::of(candidate)));
        self.abort();
        let Some((_, target)) = &self.wanted else {
            return;
        };
        if self
            .loaded
            .as_ref()
            .is_some_and(|(loaded, _)| loaded == target)
        {
            return;
        }
        self.loaded = None;
        self.scroll = 0;
        self.due = Some(now + DEBOUNCE);
    }

    /// Collect finished reads and start the debounced one. Never blocks. Returns
    /// whether the displayed preview changed.
    pub(super) fn poll(&mut self, now: Instant) -> bool {
        let mut changed = false;
        while let Ok((key, preview)) = self.receiver.try_recv() {
            changed |= self.deliver(key, preview);
        }
        if self.due.is_some_and(|due| due <= now)
            && let Some((key, target)) = &self.wanted
        {
            self.due = None;
            let options = PreviewOptions {
                line: target.line,
                before: self.height.max(10),
                after: (self.height * 2).max(30),
                ..Default::default()
            };
            let (value, key, sender) = (target.value.clone(), *key, self.sender.clone());
            let provider = self.provider.as_ref().map(Arc::clone);
            self.inflight = Some(
                self.handle
                    .spawn(async move {
                        let preview = if let Some(provider) = provider {
                            let (tx, rx) = tokio::sync::oneshot::channel();
                            match std::thread::Builder::new()
                                .name("kiri-preview".into())
                                .spawn(move || {
                                    let _ = tx.send(provider(&value, options));
                                }) {
                                Ok(_) => rx.await.unwrap_or_else(|error| Preview {
                                    error: Some(error.to_string()),
                                    ..Default::default()
                                }),
                                Err(error) => Preview {
                                    error: Some(error.to_string()),
                                    ..Default::default()
                                },
                            }
                        } else {
                            kiri_core::preview(crate::value_path(&value), options).await
                        };
                        let _ = sender.send((key, preview));
                    })
                    .abort_handle(),
            );
        }
        changed
    }

    /// Accept a read result only for the key that is still wanted.
    fn deliver(&mut self, key: Key, preview: Preview) -> bool {
        let Some((wanted, target)) = &self.wanted else {
            return false;
        };
        if *wanted != key {
            return false;
        }
        self.inflight = None;
        self.loaded = Some((target.clone(), preview));
        true
    }

    fn abort(&mut self) {
        if let Some(read) = self.inflight.take() {
            read.abort();
        }
        self.due = None;
    }

    pub(super) fn rows(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        self.height = height;
        if self.wanted.is_none() {
            return Vec::new();
        }
        self.loaded
            .as_ref()
            .map(|(_, preview)| render(preview, width, height, &mut self.scroll, &self.theme))
            .unwrap_or_default()
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.abort();
    }
}

/// First row of the window and the scroll offset that is actually in effect.
/// The focus row sits in the middle (or as close as the content allows), and
/// manual scrolling is clamped so the content always fills the pane.
fn window(rows: usize, height: usize, focus: Option<usize>, scroll: isize) -> (usize, isize) {
    let max_top = rows.saturating_sub(height);
    let base = focus
        .map_or(0, |focus| focus.saturating_sub(height / 2))
        .min(max_top);
    let top = base.saturating_add_signed(scroll).min(max_top);
    (top, top as isize - base as isize)
}

fn note(text: &str, theme: &Theme) -> Vec<Line<'static>> {
    vec![Line::styled(text.to_owned(), theme.preview_note)]
}

/// Tabs become four spaces, control characters glyphs; cut at `width` terminal cells.
fn fit(text: &str, width: usize) -> String {
    let text = display(&text.replace('\t', TAB)).into_owned();
    let mut used = 0;
    text.chars()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= width
        })
        .collect()
}

fn render(
    preview: &Preview,
    width: usize,
    height: usize,
    scroll: &mut isize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if let Some(error) = &preview.error {
        return note(&fit(&format!("[error: {error}]"), width), theme);
    }
    if preview.binary {
        return note("[binary file]", theme);
    }
    let lines = preview.lines.len();
    // A dim ellipsis row stands for the content after the window.
    let rows = lines + usize::from(preview.truncated);
    let focus = preview
        .focus
        .and_then(|line| line.checked_sub(preview.start_line))
        .map(|index| index as usize)
        .filter(|&index| index < lines);
    let (top, clamped) = window(rows, height, focus, *scroll);
    *scroll = clamped;
    let last = preview.start_line as usize + lines.saturating_sub(1);
    let digits = last.max(1).to_string().len();
    let content = width.saturating_sub(digits + 1);
    (top..rows.min(top + height))
        .map(|index| {
            let Some(text) = preview.lines.get(index) else {
                return Line::styled("…", theme.preview_note);
            };
            let number = preview.start_line as usize + index;
            let line = Line::from(vec![
                Span::styled(format!("{number:>digits$} "), theme.preview_number),
                Span::raw(fit(text, content)),
            ]);
            if focus == Some(index) {
                line.style(theme.preview_focus)
            } else {
                line
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiri_core::Location;
    use ratatui::style::Modifier;

    fn candidate(id: u64, path: &str, line: Option<u32>) -> Candidate {
        Candidate {
            id,
            text: path.to_owned(),
            value: path.as_bytes().to_vec(),
            file_target: false,
            size: None,
            modified: None,
            location: line.map(|line| Location { line, column: 1 }),
        }
    }

    fn excerpt(start_line: u32, count: u32, focus: Option<u32>, truncated: bool) -> Preview {
        Preview {
            path: "f".into(),
            start_line,
            lines: (start_line..start_line + count)
                .map(|n| format!("line {n}"))
                .collect(),
            focus,
            truncated,
            ..Default::default()
        }
    }

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn focus_stays_visible_and_centered_for_any_window() {
        for rows in 1..40 {
            for height in 1..15 {
                for focus in 0..rows {
                    let (top, scroll) = window(rows, height, Some(focus), 0);
                    assert_eq!(scroll, 0);
                    assert!(
                        (top..top + height).contains(&focus),
                        "{rows} {height} {focus}"
                    );
                    assert!(top + height <= rows.max(height));
                }
            }
        }
        // Centered when the content allows it, pinned to the ends otherwise.
        assert_eq!(window(41, 10, Some(20), 0).0, 15);
        assert_eq!(window(41, 10, Some(2), 0).0, 0);
        assert_eq!(window(41, 10, Some(40), 0).0, 31);
    }

    #[test]
    fn manual_scroll_is_clamped_to_the_content() {
        assert_eq!(window(41, 10, Some(20), 4), (19, 4));
        assert_eq!(window(41, 10, Some(20), 1000), (31, 16));
        assert_eq!(window(41, 10, Some(20), -1000), (0, -15));
        assert_eq!(window(5, 10, None, 3), (0, 0));
        let mut scroll = 1000;
        let rendered = render(
            &excerpt(1, 41, Some(21), false),
            30,
            10,
            &mut scroll,
            &Theme::default(),
        );
        assert_eq!(scroll, 16);
        assert_eq!(text(rendered.last().unwrap()), "41 line 41");
    }

    #[test]
    fn renders_gutter_focus_tabs_and_cell_width() {
        let mut preview = excerpt(8, 3, Some(9), true);
        preview.lines[0] = "\ta\u{1}".into();
        preview.lines[1] = "日本語日本語".into();
        let rows = render(&preview, 11, 10, &mut 0, &Theme::default());
        assert_eq!(rows.len(), 4);
        assert_eq!(text(&rows[0]), " 8     a\u{fffd}");
        // 3 gutter + 8 content cells: four full-width characters fit.
        assert_eq!(text(&rows[1]), " 9 日本語日");
        assert!(
            rows[1]
                .style
                .add_modifier
                .contains(Modifier::REVERSED | Modifier::BOLD)
        );
        assert!(!rows[0].style.add_modifier.contains(Modifier::REVERSED));
        assert_eq!(text(&rows[3]), "…");
    }

    #[test]
    fn palette_preview_focus_colors_only_the_focused_content() {
        use ratatui::{buffer::Buffer, layout::Rect, style::Color, widgets::Widget};

        let theme = crate::ThemeConfig {
            preset: Some(crate::ThemePreset::CatppuccinLatte),
            ..crate::ThemeConfig::default()
        }
        .theme()
        .unwrap();
        let rows = render(&excerpt(1, 2, Some(2), false), 16, 2, &mut 0, &theme);
        let area = Rect::new(0, 0, 16, 2);
        let mut buffer = Buffer::empty(area);
        ratatui::widgets::Paragraph::new(rows).render(area, &mut buffer);

        let normal = &buffer[(2, 0)];
        let focused = &buffer[(2, 1)];
        assert_eq!(normal.symbol(), "l");
        assert_eq!(focused.symbol(), "l");
        assert_eq!((normal.fg, normal.bg), (Color::Reset, Color::Reset));
        assert_eq!(
            (focused.fg, focused.bg),
            (Color::Rgb(0, 0, 0), Color::Rgb(0xcc, 0xd0, 0xda)),
        );
    }

    #[test]
    fn reports_binary_and_error_files() {
        let binary = Preview {
            binary: true,
            ..Default::default()
        };
        assert_eq!(
            text(&render(&binary, 40, 5, &mut 0, &Theme::default())[0]),
            "[binary file]"
        );
        let error = Preview {
            error: Some("no such file".into()),
            ..Default::default()
        };
        assert_eq!(
            text(&render(&error, 40, 5, &mut 0, &Theme::default())[0]),
            "[error: no such file]"
        );
    }

    #[tokio::test]
    async fn restores_hidden_preference_without_disabling_the_toggle() {
        let mut pane = Pane::new(Handle::current(), Some(false));
        assert!(!pane.visible(120));
        pane.toggle(120);
        assert!(pane.visible(120));
        assert!(!pane.visible(40));
        assert_eq!(pane.preference(), Some(true));
        pane.toggle(40);
        assert!(!pane.visible(120));
        assert_eq!(pane.preference(), Some(false));
    }

    #[tokio::test]
    async fn never_shows_a_result_for_a_superseded_selection_or_revision() {
        let mut pane = Pane::new(Handle::current(), None);
        let now = Instant::now();
        let a = candidate(1, "a.rs", Some(3));
        let b = candidate(2, "b.rs", Some(3));
        pane.want(Some(((1, 1), &a)), now);
        pane.want(Some(((2, 1), &b)), now);
        assert!(!pane.deliver((1, 1), excerpt(1, 1, None, false)));
        assert!(pane.deliver((2, 1), excerpt(1, 1, None, false)));
        // Same hit under a new query revision keeps its excerpt; a late result
        // for the old revision is still rejected.
        pane.want(Some(((7, 2), &b)), now);
        assert!(pane.loaded.is_some());
        assert!(!pane.deliver((2, 1), excerpt(1, 2, None, false)));
        assert_eq!(pane.loaded.as_ref().unwrap().1.lines.len(), 1);
        // A different line of the same file is a different preview.
        pane.want(Some(((8, 3), &candidate(8, "b.rs", Some(9)))), now);
        assert!(pane.loaded.is_none());
        assert!(!pane.deliver((7, 2), excerpt(1, 1, None, false)));
        assert!(pane.deliver((8, 3), excerpt(1, 1, None, false)));
        // While nothing is selected (pending query, hidden pane) nothing is shown and
        // late results are rejected; the same hit selected again needs no re-read.
        pane.want(None, now);
        assert!(pane.rows(20, 5).is_empty());
        assert!(!pane.deliver((8, 3), excerpt(1, 2, None, false)));
        pane.want(Some(((9, 4), &candidate(9, "b.rs", Some(9)))), now);
        assert_eq!(pane.rows(20, 5).len(), 1);
        assert!(pane.due.is_none());
    }

    #[tokio::test]
    async fn custom_preview_uses_original_value_and_focus() {
        let mut pane = Pane::new(Handle::current(), Some(true));
        pane.provider = Some(Arc::new(|value, options| Preview {
            start_line: 1,
            lines: vec![format!("{value:?}")],
            focus: options.line,
            ..Default::default()
        }));
        let item = Candidate {
            value: vec![0, 255],
            ..candidate(1, "display", Some(2))
        };
        let now = Instant::now();
        pane.want(Some(((1, 1), &item)), now);
        pane.poll(now + DEBOUNCE);
        let (key, preview) = tokio::time::timeout(Duration::from_secs(2), pane.receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(pane.deliver(key, preview));
        let (_, preview) = pane.loaded.as_ref().unwrap();
        assert_eq!(preview.lines, ["[0, 255]"]);
        assert_eq!(preview.focus, Some(2));
    }

    #[test]
    fn blocked_custom_preview_does_not_hold_runtime_open() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let blocked = std::sync::Mutex::new(blocked);
        let (started, reading) = std::sync::mpsc::channel();
        let (finished, shutdown) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let mut pane = Pane::new(runtime.handle().clone(), Some(true));
            pane.provider = Some(Arc::new(move |_, _| {
                started.send(()).unwrap();
                let _ = blocked.lock().unwrap().recv();
                Preview::default()
            }));
            let now = Instant::now();
            pane.want(Some(((1, 1), &candidate(1, "a", None))), now);
            pane.poll(now + DEBOUNCE);
            reading.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(pane);
            drop(runtime);
            finished.send(()).unwrap();
        });
        let result = shutdown.recv_timeout(Duration::from_secs(5));
        drop(release);
        worker.join().unwrap();
        result.expect("runtime must shut down before the preview provider returns");
    }

    #[tokio::test]
    async fn typed_source_hides_preview_for_plain_text_with_the_same_value() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "file contents\n").unwrap();
        let mut pane = Pane::new(Handle::current(), Some(true));
        pane.file_targets_only = true;
        let file_item = Candidate {
            value: file.into_os_string().into_encoded_bytes(),
            file_target: true,
            ..candidate(1, "note.txt", None)
        };
        let now = Instant::now();
        pane.want(Some(((1, 1), &file_item)), now);
        pane.poll(now + DEBOUNCE);
        let (key, preview) = tokio::time::timeout(Duration::from_secs(2), pane.receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(pane.deliver(key, preview));
        assert!(text(&pane.rows(80, 10)[0]).contains("file contents"));

        let plain_item = Candidate {
            id: 2,
            file_target: false,
            ..file_item
        };
        pane.want(Some(((1, 2), &plain_item)), now);
        assert!(pane.rows(80, 10).is_empty());
    }

    #[tokio::test]
    async fn debounces_then_reads_the_wanted_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let mut pane = Pane::new(Handle::current(), None);
        let start = Instant::now();
        let candidate = Candidate {
            value: path.as_os_str().as_encoded_bytes().to_vec(),
            ..candidate(1, "note.txt", Some(2))
        };
        pane.want(Some(((1, 1), &candidate)), start);
        assert!(!pane.poll(start));
        assert!(pane.inflight.is_none());
        pane.poll(start + DEBOUNCE);
        assert!(pane.inflight.is_some());
        for _ in 0..200 {
            if pane.poll(start + DEBOUNCE) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (_, preview) = pane.loaded.as_ref().expect("preview was delivered");
        assert_eq!(preview.lines, ["one", "two", "three"]);
        assert_eq!(preview.focus, Some(2));
    }
}
