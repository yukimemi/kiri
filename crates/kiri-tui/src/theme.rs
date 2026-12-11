//! Picker colors. Every surface is a ratatui [`Style`], so an embedder can
//! match its own palette (truecolor `Color::Rgb` included).

use ratatui::style::{Color, Modifier, Style};

/// Styles for each part of the picker. [`Theme::default`] uses the terminal's
/// 16 ANSI colors so it follows the user's terminal scheme; [`Theme::plain`]
/// restores the monochrome look of kiri-tui 0.6.
#[derive(Debug, Clone)]
pub struct Theme {
    /// Box borders around the query, results and preview.
    pub border: Style,
    /// Block titles (`prompt`, `Results`, `Preview`).
    pub title: Style,
    /// The `[INSERT]` tag in the query title.
    pub mode_insert: Style,
    /// The `[NORMAL]` tag in the query title.
    pub mode_normal: Style,
    /// Query input text.
    pub query: Style,
    /// A result row that is not selected.
    pub item: Style,
    /// The selected result row (applied over the whole row).
    pub selected: Style,
    /// The `> ` cursor in front of the selected row.
    pub cursor: Style,
    /// Characters that matched the query.
    pub matched: Style,
    /// `[x]` checkbox of a marked row (with `multi`).
    pub marked: Style,
    /// `[ ]` checkbox of an unmarked row (with `multi`).
    pub unmarked: Style,
    /// The status line.
    pub status: Style,
    /// Line numbers in the preview.
    pub preview_number: Style,
    /// The focused line of the preview.
    pub preview_focus: Style,
    /// Notes in the preview (`[binary file]`, errors, `…`).
    pub preview_note: Style,
}

impl Default for Theme {
    fn default() -> Self {
        let bold = |color| Style::default().fg(color).add_modifier(Modifier::BOLD);
        Self {
            border: Style::default().fg(Color::DarkGray),
            title: bold(Color::Cyan),
            mode_insert: bold(Color::Green),
            mode_normal: bold(Color::Yellow),
            query: Style::default(),
            item: Style::default(),
            selected: Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            cursor: bold(Color::Magenta),
            matched: bold(Color::Yellow),
            marked: bold(Color::Green),
            unmarked: Style::default().fg(Color::DarkGray),
            status: Style::default().fg(Color::DarkGray),
            preview_number: Style::default().fg(Color::DarkGray),
            preview_focus: Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            preview_note: Style::default().add_modifier(Modifier::DIM),
        }
    }
}

impl Theme {
    pub(super) fn clear_colors(&mut self) {
        for style in [
            &mut self.border,
            &mut self.title,
            &mut self.mode_insert,
            &mut self.mode_normal,
            &mut self.query,
            &mut self.item,
            &mut self.selected,
            &mut self.cursor,
            &mut self.matched,
            &mut self.marked,
            &mut self.unmarked,
            &mut self.status,
            &mut self.preview_number,
            &mut self.preview_focus,
            &mut self.preview_note,
        ] {
            style.fg = None;
            style.bg = None;
            style.underline_color = None;
        }
    }

    /// No colors besides the yellow match highlight and reverse-video
    /// selection, as in kiri-tui 0.6.
    pub fn plain() -> Self {
        Self {
            border: Style::default(),
            title: Style::default(),
            mode_insert: Style::default(),
            mode_normal: Style::default(),
            query: Style::default(),
            item: Style::default(),
            selected: Style::default().add_modifier(Modifier::REVERSED),
            cursor: Style::default(),
            matched: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            marked: Style::default(),
            unmarked: Style::default(),
            status: Style::default(),
            preview_number: Style::default().fg(Color::DarkGray),
            preview_focus: Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            preview_note: Style::default().add_modifier(Modifier::DIM),
        }
    }
}
